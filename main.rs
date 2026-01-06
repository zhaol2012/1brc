#![feature(portable_simd)]
#![feature(cold_path)]
#![feature(slice_split_once)]
#![feature(hasher_prefixfree_extras)]
#![feature(ptr_cast_array)]

use std::io::Write;
use std::{
    borrow::Borrow,
    collections::{BTreeMap, HashMap, btree_map::Entry},
    fs::File,
    hash::{BuildHasher, Hash, Hasher},
    mem::ManuallyDrop,
    simd::{Simd, cmp::SimdPartialEq},
};

#[cfg(unix)]
use std::os::fd::AsRawFd;

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

const HASH_K: u64 = 0xf1357aea2e62a9c5;
const HASH_SEED: u64 = 0x13198a2e03707344;

struct FastHasherBuilder;
struct FastHasher(u64);

impl BuildHasher for FastHasherBuilder {
    type Hasher = FastHasher;

    fn build_hasher(&self) -> Self::Hasher {
        FastHasher(HASH_SEED)
    }
}

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }

    fn write_length_prefix(&mut self, _len: usize) {}

    fn write(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        
        if len == 0 {
            return;
        }

        let mut acc = HASH_SEED;

        if len < 4 {
            let lo = bytes[0];
            let mid = bytes[len / 2];
            let hi = bytes[len - 1];
            acc ^= (lo as u64) | ((mid as u64) << 8) | ((hi as u64) << 16);
        } else {
            acc ^= u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as u64;
        }

        self.0 = self.0.wrapping_add(acc).wrapping_mul(HASH_K);
    }
}

const INLINE: usize = std::mem::size_of::<AllocedStrVec>();
const LAST: usize = INLINE - 1;

#[repr(C)]
union StrVec {
    inlined: [u8; INLINE],
    heap: ManuallyDrop<AllocedStrVec>,
}

#[repr(C)]
struct AllocedStrVec {
    ptr: *mut u8,
    len: usize,
}

impl Drop for AllocedStrVec {
    fn drop(&mut self) {
        let len = usize::from_le(self.len);
        let ptr = self.ptr;
        if !ptr.is_null() && len > 0 {
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr, len);
            let _ = unsafe { Box::from_raw(slice_ptr) };
        }
    }
}

unsafe impl Send for StrVec {}

impl StrVec {
    pub fn new(s: &[u8]) -> Self {
        if s.len() < INLINE {
            let mut combined = [0u8; INLINE];
            combined[..s.len()].copy_from_slice(s);
            combined[LAST] = (s.len() as u8).saturating_add(1);
            Self { inlined: combined }
        } else {
            let boxed = s.to_vec().into_boxed_slice();
            let ptr = Box::into_raw(boxed);
            Self {
                heap: ManuallyDrop::new(AllocedStrVec {
                    len: ptr.len().to_le(),
                    ptr: ptr.cast(),
                }),
            }
        }
    }
}

impl Drop for StrVec {
    fn drop(&mut self) {
        unsafe {
            if self.inlined[LAST] == 0x00 {
                ManuallyDrop::drop(&mut self.heap)
            }
        }
    }
}

impl AsRef<[u8]> for StrVec {
    fn as_ref(&self) -> &[u8] {
        unsafe {
            if self.inlined[LAST] != 0x00 {
                let len = (self.inlined[LAST] as usize).saturating_sub(1);
                std::slice::from_raw_parts(self.inlined.as_ptr(), len)
            } else {
                std::hint::cold_path();
                let len = usize::from_le(self.heap.len);
                let ptr = self.heap.ptr;
                std::slice::from_raw_parts(ptr, len)
            }
        }
    }
}

impl PartialEq for StrVec {
    fn eq(&self, other: &Self) -> bool {
        unsafe {
            // Quick check: if last bytes differ, they're definitely different
            if self.inlined[LAST] != other.inlined[LAST] {
                return false;
            }
            // For inlined strings, do full comparison
            self.as_ref() == other.as_ref()
        }
    }
}

impl Eq for StrVec {}

impl Hash for StrVec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state)
    }
}

impl Borrow<[u8]> for StrVec {
    fn borrow(&self) -> &[u8] {
        self.as_ref()
    }
}

#[derive(Debug, Clone, Copy)]
struct Stat {
    min: i16,
    max: i16,
    sum: i64,
    count: u32,
}

impl Default for Stat {
    fn default() -> Self {
        Self {
            min: i16::MAX,
            max: i16::MIN,
            sum: 0,
            count: 0,
        }
    }
}

fn main() {
    let f = File::open("measurements.txt").expect("Failed to open measurements.txt");
    let mut stats = BTreeMap::new();
    
    std::thread::scope(|scope| {
        let map = mmap(&f);
        let nthreads = std::thread::available_parallelism().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(nthreads.get());
        let chunk_size = map.len() / nthreads;
        let mut at = 0;
        
        for _ in 0..nthreads.get() {
            let start = at;
            let end = (at + chunk_size).min(map.len());
            let end = if end == map.len() {
                map.len()
            } else {
                match find_newline(&map[end..]) {
                    Some(newline_at) => end + newline_at + 1,
                    None => map.len(), // No newline found, use end of file
                }
            };
            let map = &map[start..end];
            at = end;
            let tx = tx.clone();
            scope.spawn(move || {
                let _ = tx.send(process_chunk(map));
            });
        }

        drop(tx);
        
        for one_stat in rx {
            for (k, v) in one_stat {
                let key = unsafe { String::from_utf8_unchecked(k.as_ref().to_vec()) };
                match stats.entry(key) {
                    Entry::Vacant(none) => {
                        none.insert(v);
                    }
                    Entry::Occupied(some) => {
                        let stat = some.into_mut();
                        stat.min = stat.min.min(v.min);
                        stat.sum += v.sum;
                        stat.count += v.count;
                        stat.max = stat.max.max(v.max);
                    }
                }
            }
        }
    });

    print_results(stats);
}

#[inline(never)]
fn print_results(stats: BTreeMap<String, Stat>) {
    let stdout = std::io::stdout();
    let stdout = stdout.lock();
    let mut writer = std::io::BufWriter::new(stdout);
    
    write!(writer, "{{").unwrap();
    
    let stats: BTreeMap<&str, Stat> = stats
        .iter()
        .map(|(k, v)| (unsafe { std::str::from_utf8_unchecked(k.as_ref()) }, *v))
        .collect();
    
    let mut stats_iter = stats.into_iter().peekable();
    
    while let Some((station, stat)) = stats_iter.next() {
        write!(
            writer,
            "{station}={:.1}/{:.1}/{:.1}",
            (stat.min as f64) / 10.,
            (stat.sum as f64) / 10. / (stat.count as f64),
            (stat.max as f64) / 10.
        )
        .unwrap();
        
        if stats_iter.peek().is_some() {
            write!(writer, ", ").unwrap();
        }
    }
    
    writeln!(writer, "}}").unwrap();
}

#[inline(never)]
fn process_chunk(map: &[u8]) -> HashMap<StrVec, Stat, FastHasherBuilder> {
    let mut stats = HashMap::with_capacity_and_hasher(1_024, FastHasherBuilder);
    let mut at = 0;
    
    while at < map.len() {
        match find_newline(&map[at..]) {
            Some(newline_at) => {
                let line = &map[at..at + newline_at];
                at += newline_at + 1;
                
                if let Some((station, temperature)) = split_at_semicolon(line) {
                    let t = parse_temperature(temperature);
                    update_stats(&mut stats, station, t);
                }
            }
            None => break, // No more newlines, we're done
        }
    }
    
    stats
}

fn update_stats(stats: &mut HashMap<StrVec, Stat, FastHasherBuilder>, station: &[u8], t: i16) {
    stats
        .entry(StrVec::new(station))
        .and_modify(|s| {
            s.min = s.min.min(t);
            s.max = s.max.max(t);
            s.sum += i64::from(t);
            s.count += 1;
        })
        .or_insert(Stat {
            min: t,
            max: t,
            sum: i64::from(t),
            count: 1,
        });
}

fn split_at_semicolon(buffer: &[u8]) -> Option<(&[u8], &[u8])> {
    if buffer.len() < 5 {
        return buffer.iter().position(|&b| b == b';')
            .map(|pos| (&buffer[..pos], &buffer[pos + 1..]));
    }
    
    // Search from the end (temperature is at most 5 chars: -XX.X)
    let mut pos = buffer.len().saturating_sub(6);
    
    while pos < buffer.len() {
        if buffer[pos] == b';' {
            return Some((&buffer[..pos], &buffer[pos + 1..]));
        }
        pos += 1;
    }
    
    None
}

pub fn find_newline(buffer: &[u8]) -> Option<usize> {
    const LANES: usize = 32;
    const SPLAT: Simd<u8, LANES> = Simd::splat(b'\n');

    let mut i = 0;
    let mut remaining = buffer;
    
    while let Some((chunk, rest)) = remaining.split_first_chunk::<LANES>() {
        let bytes = Simd::<u8, LANES>::from_array(*chunk);
        if let Some(set) = bytes.simd_eq(SPLAT).first_set() {
            return Some(set + i);
        }
        i += LANES;
        remaining = rest;
    }

    let bytes = Simd::<u8, LANES>::load_or_default(remaining);
    bytes.simd_eq(SPLAT).first_set().map(|set| set + i)
}

#[inline]
fn parse_temperature(t: &[u8]) -> i16 {
    let tlen = t.len();
    
    if tlen < 3 {
        return 0; // Invalid temperature, return 0
    }
    
    let is_neg = t[0] == b'-';
    let sign = if is_neg { -1 } else { 1 };
    let skip = if is_neg { 1 } else { 0 };
    
    let has_dd = tlen - skip == 4;
    
    let t1 = if has_dd {
        100 * i16::from(t[skip] - b'0')
    } else {
        10 * i16::from(t[skip] - b'0')
    };
    
    let t2 = if has_dd {
        10 * i16::from(t[skip + 1] - b'0')
    } else {
        0
    };
    
    let t3 = i16::from(t[tlen - 1] - b'0');
    
    sign * (t1 + t2 + t3)
}

#[test]
fn test_parse_temperature() {
    assert_eq!(parse_temperature(b"0.0"), 0);
    assert_eq!(parse_temperature(b"9.2"), 92);
    assert_eq!(parse_temperature(b"-9.2"), -92);
    assert_eq!(parse_temperature(b"98.2"), 982);
    assert_eq!(parse_temperature(b"-98.2"), -982);
}

#[cfg(unix)]
fn mmap(f: &File) -> &'_ [u8] {
    let len = f.metadata().unwrap().len();
    unsafe {
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            len as libc::size_t,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            f.as_raw_fd(),
            0,
        );

        if ptr == libc::MAP_FAILED {
            panic!("mmap failed: {:?}", std::io::Error::last_os_error());
        }
        
        if libc::madvise(ptr, len as libc::size_t, libc::MADV_SEQUENTIAL) != 0 {
            panic!("madvise failed: {:?}", std::io::Error::last_os_error())
        }
        
        std::slice::from_raw_parts(ptr as *const u8, len as usize)
    }
}

#[cfg(windows)]
fn mmap(f: &File) -> &'_ [u8] {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
    };

    let len = f.metadata().unwrap().len();
    unsafe {
        let hfile = f.as_raw_handle();

        let hmap = CreateFileMappingW(
            hfile as isize,
            std::ptr::null_mut(),
            PAGE_READONLY,
            0,
            0,
            std::ptr::null(),
        );

        if hmap == 0 {
            panic!("CreateFileMappingW failed: {:?}", std::io::Error::last_os_error());
        }

        let view = MapViewOfFile(hmap, FILE_MAP_READ, 0, 0, 0);
        if view.Value.is_null() {
            CloseHandle(hmap);
            panic!("MapViewOfFile failed: {:?}", std::io::Error::last_os_error());
        }

        std::slice::from_raw_parts(view.Value as *const u8, len as usize)
    }
}