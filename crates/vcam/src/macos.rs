use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::{Device, Error, Format, PixelFormat, Result, VirtualCamera};

pub const DEVICE_ID: &str = "dal";
const DEVICE_NAME: &str = "Shuttercast";
const BUNDLE: &str = "Shuttercast.camera";
const SYSTEM_PLUGIN_DIR: &str = "/Library/CoreMediaIO/Plug-Ins/DAL";
const USER_PLUGIN_DIR: &str = "Library/CoreMediaIO/Plug-Ins/DAL";

const SHM_NAME: &[u8] = b"/shuttercast-vcam\0";
const MAGIC: u32 = u32::from_be_bytes(*b"SCVC");
const VERSION: u32 = 1;
const FPS: u32 = 30;
const SLOTS: u32 = 3;
const SUPPORTED: [(u32, u32); 3] = [(640, 360), (1280, 720), (1920, 1080)];

const SLOT_HEADER: usize = 8;

#[repr(C)]
#[allow(dead_code)]
struct Header {
    magic: AtomicU32,
    version: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    fps: AtomicU32,
    frame_size: AtomicU32,
    slots: AtomicU32,
    reserved: AtomicU32,
    published: AtomicU64,
    epoch: AtomicU64,
}

const HEADER_SIZE: usize = std::mem::size_of::<Header>();

/// Combine the creator's pid with a monotonic timestamp so every publisher
/// generation has a distinct epoch (pid in the high 32 bits, monotonic ns low).
fn new_epoch(pid: i32) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let monotonic = unsafe {
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) == 0 {
            (ts.tv_sec as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(ts.tv_nsec as u64)
        } else {
            0
        }
    };
    ((pid as u32 as u64) << 32) | (monotonic & 0xFFFF_FFFF)
}

/// `kill(pid, 0)` reports whether the publisher that created this SHM mapping
/// is still alive (EPERM means it exists but belongs to another user).
fn publisher_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

const fn align8(size: usize) -> usize {
    (size + 7) & !7
}

fn slot_stride(frame_size: usize) -> usize {
    SLOT_HEADER + align8(frame_size)
}

fn total_len(frame_size: usize, slots: usize) -> usize {
    HEADER_SIZE + slots * slot_stride(frame_size)
}

fn supported(width: u32, height: u32) -> bool {
    SUPPORTED.contains(&(width, height))
}

fn plugin_dirs() -> [Option<PathBuf>; 2] {
    let system = Path::new(SYSTEM_PLUGIN_DIR).join(BUNDLE);
    let user =
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(USER_PLUGIN_DIR).join(BUNDLE));
    [Some(system), user]
}

fn installed() -> bool {
    plugin_dirs()
        .into_iter()
        .flatten()
        .any(|path| path.is_dir())
}

fn last_os_error() -> Error {
    io::Error::last_os_error().into()
}

fn create_mapping(total: usize) -> Result<(*mut u8, RawFd, bool)> {
    let name = SHM_NAME.as_ptr().cast::<libc::c_char>();
    let mut created = false;
    let mut fd =
        unsafe { libc::shm_open(name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(error.into());
        }
        fd = unsafe { libc::shm_open(name, libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(last_os_error());
        }
    } else {
        created = true;
    }
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let too_small = created
        || unsafe { libc::fstat(fd, stat.as_mut_ptr()) != 0 }
        || unsafe { stat.assume_init().st_size < total as libc::off_t };
    if too_small && unsafe { libc::ftruncate(fd, total as libc::off_t) } != 0 {
        let error = last_os_error();
        unsafe {
            libc::close(fd);
        }
        if created {
            unsafe {
                libc::shm_unlink(name);
            }
        }
        return Err(error);
    }
    let mapping = unsafe {
        libc::mmap(
            ptr::null_mut(),
            total,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if mapping == libc::MAP_FAILED {
        let error = last_os_error();
        unsafe {
            libc::close(fd);
        }
        if created {
            unsafe {
                libc::shm_unlink(name);
            }
        }
        return Err(error);
    }
    Ok((mapping.cast::<u8>(), fd, created))
}

struct Publisher {
    base: *mut u8,
    len: usize,
    fd: RawFd,
    created: bool,
    format: Format,
    frames: u64,
    open: bool,
}

unsafe impl Send for Publisher {}

impl Publisher {
    fn shutdown(&mut self) -> Result<()> {
        if !self.open {
            return Ok(());
        }
        self.open = false;
        unsafe {
            let header = &*(self.base as *const Header);
            header.magic.store(0, Ordering::Release);
            libc::munmap(self.base.cast(), self.len);
        }
        let mut failure = None;
        unsafe {
            libc::close(self.fd);
        }
        if self.created {
            let name = SHM_NAME.as_ptr().cast::<libc::c_char>();
            if unsafe { libc::shm_unlink(name) } != 0 {
                failure = Some(last_os_error());
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl VirtualCamera for Publisher {
    fn format(&self) -> Format {
        self.format
    }

    fn write(&mut self, frame: &[u8]) -> Result<bool> {
        let expected = self.format.frame_size();
        if frame.len() != expected {
            return Err(Error::FrameSize {
                got: frame.len(),
                expected,
            });
        }
        if !self.open {
            return Ok(false);
        }
        let index = self.frames;
        let stride = slot_stride(expected);
        let slot = (index % SLOTS as u64) as usize;
        let slot_ptr = unsafe { self.base.add(HEADER_SIZE + slot * stride) };
        let sequence = unsafe { &*(slot_ptr as *const AtomicU64) };
        sequence.store(index * 2 + 1, Ordering::Release);
        unsafe {
            ptr::copy_nonoverlapping(frame.as_ptr(), slot_ptr.add(SLOT_HEADER), expected);
        }
        sequence.store(index * 2 + 2, Ordering::Release);
        self.frames = index + 1;
        let header = unsafe { &*(self.base as *const Header) };
        header.published.store(index + 1, Ordering::Release);
        Ok(true)
    }

    fn close(&mut self) -> Result<()> {
        self.shutdown()
    }
}

pub fn devices() -> Result<Vec<Device>> {
    if !installed() {
        return Ok(Vec::new());
    }
    Ok(vec![Device {
        id: DEVICE_ID.to_string(),
        name: DEVICE_NAME.to_string(),
    }])
}

pub fn formats(_id: &str) -> &'static [PixelFormat] {
    &[PixelFormat::Yuyv]
}

pub fn open(id: &str, format: Format) -> Result<Box<dyn VirtualCamera>> {
    if id != DEVICE_ID {
        return Err(Error::NotFound(id.to_string()));
    }
    if format.pixel != PixelFormat::Yuyv || !supported(format.width, format.height) {
        return Err(Error::FormatRejected(
            format.width,
            format.height,
            format.pixel,
        ));
    }
    let size = format.frame_size();
    let total = total_len(size, SLOTS as usize);
    let (base, fd, created) = create_mapping(total)?;
    let epoch = new_epoch(unsafe { libc::getpid() });
    let header = unsafe { &*(base as *const Header) };
    if !created {
        let previous = header.epoch.load(Ordering::Acquire);
        if header.magic.load(Ordering::Acquire) == MAGIC && publisher_alive((previous >> 32) as i32)
        {
            unsafe {
                libc::munmap(base.cast(), total);
                libc::close(fd);
            }
            return Err(Error::Platform(
                "another Shuttercast virtual camera publisher is already active".to_string(),
            ));
        }
    }
    unsafe {
        // Only the creator (or a successor taking over a dead publisher)
        // initializes the header and slot sequence words; frame bytes are never
        // zero-filled on a second open().
        ptr::write_bytes(base, 0, HEADER_SIZE);
        for slot in 0..SLOTS {
            ptr::write_bytes(
                base.add(HEADER_SIZE + slot as usize * slot_stride(size)),
                0,
                SLOT_HEADER,
            );
        }
        header.version.store(VERSION, Ordering::Relaxed);
        header.width.store(format.width, Ordering::Relaxed);
        header.height.store(format.height, Ordering::Relaxed);
        header.fps.store(FPS, Ordering::Relaxed);
        header.frame_size.store(size as u32, Ordering::Relaxed);
        header.slots.store(SLOTS, Ordering::Relaxed);
        header.published.store(0, Ordering::Relaxed);
        header.epoch.store(epoch, Ordering::Release);
        header.magic.store(MAGIC, Ordering::Release);
    }
    tracing::info!(
        device = DEVICE_ID,
        ?format,
        size,
        epoch,
        "virtual camera ready"
    );
    Ok(Box::new(Publisher {
        base,
        len: total,
        fd,
        created,
        format,
        frames: 0,
        open: true,
    }))
}

pub fn hint() -> Option<String> {
    if installed() {
        return None;
    }
    Some("install the Shuttercast camera plugin with: scripts/macos-camera.sh install".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_layout_is_stable() {
        assert_eq!(HEADER_SIZE, 48);
    }

    #[test]
    fn slots_are_aligned_to_eight_bytes() {
        let frame = Format::new(1280, 720).frame_size();
        assert_eq!(frame % 8, 0);
        assert_eq!(slot_stride(frame), frame + SLOT_HEADER);
        assert_eq!(total_len(frame, 3), 48 + 3 * (frame + SLOT_HEADER));
    }

    #[test]
    fn epoch_encodes_the_creator_pid() {
        let pid = unsafe { libc::getpid() };
        assert_eq!((new_epoch(pid) >> 32) as i32, pid);
        assert!(publisher_alive(pid));
        assert!(!publisher_alive(0));
    }

    #[test]
    fn close_is_idempotent() {
        let mut publisher = Publisher {
            base: ptr::null_mut(),
            len: 0,
            fd: -1,
            created: false,
            format: Format::new(640, 360),
            frames: 0,
            open: false,
        };
        assert!(publisher.close().is_ok());
        assert!(publisher.close().is_ok());
        assert_eq!(publisher.format().pixel, PixelFormat::Yuyv);
    }

    #[test]
    fn only_the_supported_sizes_are_accepted() {
        for (width, height) in SUPPORTED {
            assert!(supported(width, height));
        }
        assert!(!supported(640, 480));
        assert!(!supported(0, 0));
        let error = open(DEVICE_ID, Format::new(640, 480)).err().unwrap();
        assert!(matches!(error, Error::FormatRejected(640, 480, _)));
        let error = open("other", Format::new(1280, 720)).err().unwrap();
        assert!(matches!(error, Error::NotFound(_)));
    }
}
