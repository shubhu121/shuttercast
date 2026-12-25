use std::os::fd::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub(crate) const NAME: &[u8] = b"/shuttercast-vcam\0";
pub(crate) const MAGIC: u32 = u32::from_be_bytes(*b"SCVC");
pub(crate) const VERSION: u32 = 1;
pub(crate) const FPS: u32 = 30;
const SLOT_HEADER: usize = 8;
const MAX_SLOTS: u32 = 3;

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

const fn align8(size: usize) -> usize {
    (size + 7) & !7
}

fn slot_stride(frame_size: usize) -> usize {
    SLOT_HEADER + align8(frame_size)
}

pub(crate) fn supported(width: u32, height: u32) -> bool {
    matches!((width, height), (640, 360) | (1280, 720) | (1920, 1080))
}

pub(crate) struct Reader {
    base: *mut u8,
    len: usize,
    fd: RawFd,
    width: u32,
    height: u32,
    frame_size: usize,
    stride: usize,
    slots: u32,
    epoch: u64,
    last: u64,
}

unsafe impl Send for Reader {}

fn close_mapping(fd: RawFd, base: *mut u8, len: usize) {
    unsafe {
        libc::munmap(base.cast(), len);
        libc::close(fd);
    }
}

impl Reader {
    pub(crate) fn open() -> Option<Self> {
        let name = NAME.as_ptr().cast::<libc::c_char>();
        let fd = unsafe { libc::shm_open(name, libc::O_RDONLY, 0) };
        if fd < 0 {
            return None;
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
            unsafe {
                libc::close(fd);
            }
            return None;
        }
        let stat = unsafe { stat.assume_init() };
        let len = stat.st_size;
        if len < HEADER_SIZE as libc::off_t {
            unsafe {
                libc::close(fd);
            }
            return None;
        }
        let mapping = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            unsafe {
                libc::close(fd);
            }
            return None;
        }
        let base = mapping.cast::<u8>();
        let header = unsafe { &*(base as *const Header) };
        let valid = header.magic.load(Ordering::Acquire) == MAGIC
            && header.version.load(Ordering::Relaxed) == VERSION;
        if !valid {
            close_mapping(fd, base, len as usize);
            return None;
        }
        let width = header.width.load(Ordering::Relaxed);
        let height = header.height.load(Ordering::Relaxed);
        let fps = header.fps.load(Ordering::Relaxed);
        let frame_size = header.frame_size.load(Ordering::Relaxed) as usize;
        let slots = header.slots.load(Ordering::Relaxed);
        let expected = width as usize * height as usize * 2;
        if !supported(width, height)
            || fps != FPS
            || frame_size == 0
            || frame_size != expected
            || slots == 0
            || slots > MAX_SLOTS
        {
            close_mapping(fd, base, len as usize);
            return None;
        }
        let stride = slot_stride(frame_size);
        let total = HEADER_SIZE + slots as usize * stride;
        if (len as usize) < total {
            close_mapping(fd, base, len as usize);
            return None;
        }
        Some(Self {
            base,
            len: len as usize,
            fd,
            width,
            height,
            frame_size,
            stride,
            slots,
            epoch: header.epoch.load(Ordering::Acquire),
            last: 0,
        })
    }

    pub(crate) fn dims(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn is_current(&self) -> bool {
        let header = unsafe { &*(self.base as *const Header) };
        header.magic.load(Ordering::Acquire) == MAGIC
            && header.version.load(Ordering::Relaxed) == VERSION
            && header.width.load(Ordering::Relaxed) == self.width
            && header.height.load(Ordering::Relaxed) == self.height
            && header.fps.load(Ordering::Relaxed) == FPS
            && header.frame_size.load(Ordering::Relaxed) as usize == self.frame_size
            && header.slots.load(Ordering::Relaxed) == self.slots
            && header.epoch.load(Ordering::Acquire) == self.epoch
    }

    pub(crate) fn pending(&mut self) -> bool {
        let header = unsafe { &*(self.base as *const Header) };
        if header.magic.load(Ordering::Relaxed) != MAGIC {
            return false;
        }
        let published = header.published.load(Ordering::Acquire);
        if published < self.last {
            self.last = 0;
        }
        published != 0 && published != self.last
    }

    pub(crate) fn read_into(
        &mut self,
        dst: *mut u8,
        dst_stride: usize,
        row_bytes: usize,
        rows: usize,
    ) -> bool {
        if row_bytes == 0 || rows == 0 || row_bytes * rows > self.frame_size {
            return false;
        }
        let header = unsafe { &*(self.base as *const Header) };
        let published = header.published.load(Ordering::Acquire);
        if published == 0 || published == self.last {
            return false;
        }
        let slot = ((published - 1) % self.slots as u64) as usize;
        let slot_ptr = unsafe { self.base.add(HEADER_SIZE + slot * self.stride) };
        let sequence = unsafe { &*(slot_ptr as *const AtomicU64) };
        let before = sequence.load(Ordering::Acquire);
        if before != published * 2 {
            return false;
        }
        let source = unsafe { slot_ptr.add(SLOT_HEADER) };
        for row in 0..rows {
            unsafe {
                ptr::copy_nonoverlapping(
                    source.add(row * row_bytes),
                    dst.add(row * dst_stride),
                    row_bytes,
                );
            }
        }
        let after = sequence.load(Ordering::Acquire);
        if after != before {
            return false;
        }
        self.last = published;
        true
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        close_mapping(self.fd, self.base, self.len);
    }
}

pub(crate) fn probe() -> Option<(u32, u32)> {
    Reader::open().map(|reader| reader.dims())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_layout_is_stable() {
        assert_eq!(HEADER_SIZE, 48);
        assert_eq!(MAX_SLOTS, 3);
        assert_eq!(slot_stride(1280 * 720 * 2), 1280 * 720 * 2 + SLOT_HEADER);
    }
}
