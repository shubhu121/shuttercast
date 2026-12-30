use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr;

use crate::{Device, Error, Format, PixelFormat, Result, VirtualCamera};

const MAX_DEVICES: u32 = 64;
const DRIVER: &str = "v4l2loopback";
const MMAP_BUFFERS: u32 = 4;
/// Max EFAULT recovery attempts on the LP #2193575 v4l2loopback regression
/// before permanently falling back to `write()`.
const MAX_EFAULT_RECOVERIES: u32 = 3;

const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_FIELD_NONE: u32 = 1;
// linux/videodev2.h: V4L2_CAP_VIDEO_OUTPUT = 0x00000002 (bit 1).
const V4L2_CAP_VIDEO_OUTPUT: u32 = 1 << 1;
const V4L2_CAP_STREAMING: u32 = 1 << 26;
const V4L2_MEMORY_MMAP: u32 = 1;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

#[repr(C)]
#[derive(Default)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
struct V4l2Format {
    kind: u32,
    // struct v4l2_format has 4 bytes of padding before the union (fmt starts
    // at offset 8; v4l2_pix_format starts there too).
    _align: u32,
    data: [u8; 200],
}

#[repr(C)]
#[derive(Default)]
struct V4l2RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Timecode {
    kind: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
union V4l2Memory {
    offset: u32,
    userptr: usize,
}

impl Default for V4l2Memory {
    fn default() -> Self {
        Self { offset: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Buffer {
    index: u32,
    kind: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: libc::timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m: V4l2Memory,
    length: u32,
    reserved2: u32,
    reserved: u32,
}

const fn ioc(direction: u32, kind: u8, number: u8, size: usize) -> u32 {
    (direction << 30) | ((size as u32) << 16) | ((kind as u32) << 8) | number as u32
}

// VIDIOC_QUERYCAP is _IOR('V', 0, struct v4l2_capability) (read-only), not
// _IOWR — the kernel rejects the wrong direction with ENOTTY.
const VIDIOC_QUERYCAP: u32 = ioc(IOC_READ, b'V', 0, std::mem::size_of::<V4l2Capability>());
const VIDIOC_S_FMT: u32 = ioc(
    IOC_READ | IOC_WRITE,
    b'V',
    5,
    std::mem::size_of::<V4l2Format>(),
);
const VIDIOC_REQBUFS: u32 = ioc(
    IOC_READ | IOC_WRITE,
    b'V',
    8,
    std::mem::size_of::<V4l2RequestBuffers>(),
);
const VIDIOC_QUERYBUF: u32 = ioc(
    IOC_READ | IOC_WRITE,
    b'V',
    9,
    std::mem::size_of::<V4l2Buffer>(),
);
const VIDIOC_QBUF: u32 = ioc(
    IOC_READ | IOC_WRITE,
    b'V',
    15,
    std::mem::size_of::<V4l2Buffer>(),
);
const VIDIOC_DQBUF: u32 = ioc(
    IOC_READ | IOC_WRITE,
    b'V',
    17,
    std::mem::size_of::<V4l2Buffer>(),
);
const VIDIOC_STREAMON: u32 = ioc(IOC_WRITE, b'V', 18, std::mem::size_of::<u32>());
const VIDIOC_STREAMOFF: u32 = ioc(IOC_WRITE, b'V', 19, std::mem::size_of::<u32>());

const fn fourcc(tag: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*tag)
}

fn pixelformat(pixel: PixelFormat) -> u32 {
    match pixel {
        PixelFormat::Yuyv => fourcc(b"YUYV"),
        PixelFormat::Nv12 => fourcc(b"NV12"),
    }
}

fn text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

/// v4l2loopback 0.12+ reports the driver as `"v4l2 loopback"` (with a space)
/// on some kernels, older builds use `"v4l2loopback"`. Accept both spellings.
fn is_loopback_driver(driver: &str) -> bool {
    driver
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect::<String>()
        == DRIVER
}

fn device_path(index: u32) -> PathBuf {
    PathBuf::from(format!("/dev/video{index}"))
}

fn open_device(path: &Path, write: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

fn open_device_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

fn ioctl(fd: RawFd, request: u32, argument: *mut c_void) -> io::Result<i32> {
    let result = unsafe { libc::ioctl(fd, request as _, argument) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn query_capability(fd: RawFd) -> io::Result<V4l2Capability> {
    let mut capability = V4l2Capability::default();
    ioctl(
        fd,
        VIDIOC_QUERYCAP,
        (&mut capability as *mut V4l2Capability).cast(),
    )?;
    Ok(capability)
}

fn request_format(format: Format) -> V4l2Format {
    let mut raw = V4l2Format {
        kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        _align: 0,
        data: [0; 200],
    };
    let pix = V4l2PixFormat {
        width: format.width,
        height: format.height,
        pixelformat: pixelformat(format.pixel),
        field: V4L2_FIELD_NONE,
        ..V4l2PixFormat::default()
    };
    unsafe { std::ptr::write_unaligned(raw.data.as_mut_ptr().cast::<V4l2PixFormat>(), pix) };
    raw
}

fn read_format(raw: &V4l2Format) -> V4l2PixFormat {
    unsafe { std::ptr::read_unaligned(raw.data.as_ptr().cast::<V4l2PixFormat>()) }
}

#[derive(Clone, Copy)]
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// The mmap region is owned by this Loopback and only accessed through &mut self.
unsafe impl Send for Mapping {}

#[derive(Default)]
struct MmapState {
    maps: Vec<Option<Mapping>>,
    streaming: bool,
    faults: u32,
}

enum MmapWrite {
    Done,
    WouldBlock,
    Fallback,
}

impl MmapState {
    /// Full MMAP ring setup: REQBUFS -> QUERYBUF -> mmap -> QBUF -> STREAMON.
    fn start(&mut self, fd: RawFd) -> io::Result<()> {
        let mut request = V4l2RequestBuffers {
            count: MMAP_BUFFERS,
            kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            ..V4l2RequestBuffers::default()
        };
        ioctl(
            fd,
            VIDIOC_REQBUFS,
            (&mut request as *mut V4l2RequestBuffers).cast(),
        )?;
        if request.count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "v4l2loopback returned zero MMAP buffers",
            ));
        }
        let count = request.count;
        self.maps.reserve(count as usize);
        for index in 0..count {
            let mut buf = V4l2Buffer {
                index,
                kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..V4l2Buffer::default()
            };
            if let Err(error) = ioctl(fd, VIDIOC_QUERYBUF, (&mut buf as *mut V4l2Buffer).cast()) {
                self.shutdown(fd);
                return Err(error);
            }
            let len = buf.length as usize;
            if len == 0 {
                self.shutdown(fd);
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "v4l2loopback returned a zero-length MMAP buffer",
                ));
            }
            let offset = unsafe { buf.m.offset } as libc::off_t;
            let mapped = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    offset,
                )
            };
            if mapped == libc::MAP_FAILED {
                let error = io::Error::last_os_error();
                self.shutdown(fd);
                return Err(error);
            }
            self.maps.push(Some(Mapping {
                ptr: mapped.cast::<u8>(),
                len,
            }));
        }
        for index in 0..count {
            let mut buf = V4l2Buffer {
                index,
                kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..V4l2Buffer::default()
            };
            if let Err(error) = ioctl(fd, VIDIOC_QBUF, (&mut buf as *mut V4l2Buffer).cast()) {
                self.shutdown(fd);
                return Err(error);
            }
        }
        let mut kind = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        if let Err(error) = ioctl(fd, VIDIOC_STREAMON, (&mut kind as *mut u32).cast()) {
            self.shutdown(fd);
            return Err(error);
        }
        self.streaming = true;
        self.faults = 0;
        Ok(())
    }

    /// STREAMOFF + munmap + release buffers so the fd can be used with `write()`.
    fn shutdown(&mut self, fd: RawFd) {
        if self.streaming {
            let mut kind = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            let _ = ioctl(fd, VIDIOC_STREAMOFF, (&mut kind as *mut u32).cast());
            self.streaming = false;
        }
        for mapping in self.maps.drain(..).flatten() {
            unsafe {
                libc::munmap(mapping.ptr.cast(), mapping.len);
            }
        }
        let mut request = V4l2RequestBuffers {
            count: 0,
            kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            ..V4l2RequestBuffers::default()
        };
        let _ = ioctl(
            fd,
            VIDIOC_REQBUFS,
            (&mut request as *mut V4l2RequestBuffers).cast(),
        );
    }

    /// LP #2193575: if a reader calls REQBUFS the writer's MMAP ring starts
    /// returning EFAULT on DQBUF. Re-REQBUFS/re-stream to rebuild the ring.
    fn recover(&mut self, fd: RawFd) -> io::Result<()> {
        self.shutdown(fd);
        self.start(fd)
    }

    /// DQBUF -> copy frame -> QBUF. Any unexpected error triggers a fallback
    /// to the reliable `write()` path rather than killing the stream.
    fn write(&mut self, fd: RawFd, frame: &[u8]) -> io::Result<MmapWrite> {
        loop {
            let mut buf = V4l2Buffer {
                index: 0,
                kind: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..V4l2Buffer::default()
            };
            match ioctl(fd, VIDIOC_DQBUF, (&mut buf as *mut V4l2Buffer).cast()) {
                Ok(_) => {
                    let Some(mapping) = self
                        .maps
                        .get(buf.index as usize)
                        .copied()
                        .flatten()
                        .filter(|mapping| mapping.len >= frame.len())
                    else {
                        return Ok(MmapWrite::Fallback);
                    };
                    unsafe {
                        ptr::copy_nonoverlapping(frame.as_ptr(), mapping.ptr, frame.len());
                    }
                    buf.bytesused = frame.len() as u32;
                    if let Err(error) = ioctl(fd, VIDIOC_QBUF, (&mut buf as *mut V4l2Buffer).cast())
                    {
                        tracing::warn!(%error, "MMAP QBUF failed; falling back to write()");
                        return Ok(MmapWrite::Fallback);
                    }
                    self.faults = 0;
                    return Ok(MmapWrite::Done);
                }
                Err(error) if error.raw_os_error() == Some(libc::EFAULT) => {
                    if self.faults >= MAX_EFAULT_RECOVERIES {
                        return Ok(MmapWrite::Fallback);
                    }
                    self.faults += 1;
                    tracing::warn!(
                        attempt = self.faults,
                        "VIDIOC_DQBUF returned EFAULT; rebuilding MMAP ring"
                    );
                    if let Err(recovery) = self.recover(fd) {
                        tracing::warn!(%recovery, "MMAP recovery failed; falling back to write()");
                        return Ok(MmapWrite::Fallback);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(MmapWrite::WouldBlock);
                }
                Err(error) => {
                    tracing::warn!(%error, "VIDIOC_DQBUF failed; falling back to write()");
                    return Ok(MmapWrite::Fallback);
                }
            }
        }
    }
}

enum IoMode {
    Write,
    Mmap(MmapState),
}

struct Loopback {
    file: File,
    format: Format,
    size: usize,
    mode: IoMode,
    closed: bool,
}

impl Loopback {
    fn fallback_to_write(&mut self, fd: RawFd) {
        if let IoMode::Mmap(state) = &mut self.mode {
            state.shutdown(fd);
        }
        self.mode = IoMode::Write;
        tracing::info!(device = ?self.format, "switched virtual camera to write() fallback");
    }

    fn write_via_write(&self, frame: &[u8]) -> Result<bool> {
        let fd = self.file.as_raw_fd();
        loop {
            let written = unsafe { libc::write(fd, frame.as_ptr().cast(), frame.len()) };
            if written as usize == frame.len() {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::WouldBlock => return Ok(false),
                io::ErrorKind::Interrupted => continue,
                _ => return Err(error.into()),
            }
        }
    }

    fn write_via_mmap(&mut self, frame: &[u8]) -> Result<bool> {
        let fd = self.file.as_raw_fd();
        let IoMode::Mmap(state) = &mut self.mode else {
            unreachable!("write_via_mmap called without MMAP mode");
        };
        match state.write(fd, frame) {
            Ok(MmapWrite::Done) => Ok(true),
            Ok(MmapWrite::WouldBlock) => Ok(false),
            Ok(MmapWrite::Fallback) => {
                self.fallback_to_write(fd);
                self.write_via_write(frame)
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl VirtualCamera for Loopback {
    fn format(&self) -> Format {
        self.format
    }

    fn write(&mut self, frame: &[u8]) -> Result<bool> {
        if frame.len() != self.size {
            return Err(Error::FrameSize {
                got: frame.len(),
                expected: self.size,
            });
        }
        if self.closed {
            return Ok(false);
        }
        match self.mode {
            IoMode::Write => self.write_via_write(frame),
            IoMode::Mmap(_) => self.write_via_mmap(frame),
        }
    }

    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if let IoMode::Mmap(state) = &mut self.mode {
            state.shutdown(self.file.as_raw_fd());
        }
        self.mode = IoMode::Write;
        Ok(())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

pub fn devices() -> Result<Vec<Device>> {
    let mut found = Vec::new();
    for index in 0..MAX_DEVICES {
        let path = device_path(index);
        if !path.exists() {
            continue;
        }
        let Ok(file) = open_device(&path, false) else {
            continue;
        };
        let Ok(capability) = query_capability(file.as_raw_fd()) else {
            continue;
        };
        if is_loopback_driver(&text(&capability.driver)) {
            found.push(Device {
                id: index.to_string(),
                name: text(&capability.card),
            });
        }
    }
    Ok(found)
}

pub fn formats(_id: &str) -> &'static [PixelFormat] {
    &[PixelFormat::Yuyv, PixelFormat::Nv12]
}

pub fn open(id: &str, format: Format) -> Result<Box<dyn VirtualCamera>> {
    let index: u32 = id.parse().map_err(|_| Error::NotFound(id.to_string()))?;
    let path = device_path(index);
    let file = open_device_rw(&path)?;
    let capability = query_capability(file.as_raw_fd())?;
    let shown = path.display().to_string();
    if !is_loopback_driver(&text(&capability.driver))
        || capability.capabilities & V4L2_CAP_VIDEO_OUTPUT == 0
    {
        return Err(Error::NotVirtual(shown));
    }
    if !format.is_valid() {
        return Err(Error::FormatRejected(
            format.width,
            format.height,
            format.pixel,
        ));
    }
    let mut requested = request_format(format);
    ioctl(
        file.as_raw_fd(),
        VIDIOC_S_FMT,
        (&mut requested as *mut V4l2Format).cast(),
    )
    .map_err(|error| Error::Platform(format!("cannot set {format:?} on {shown}: {error}")))?;
    let negotiated = read_format(&requested);
    if negotiated.width != format.width
        || negotiated.height != format.height
        || negotiated.pixelformat != pixelformat(format.pixel)
    {
        return Err(Error::FormatRejected(
            negotiated.width,
            negotiated.height,
            format.pixel,
        ));
    }
    let size = match negotiated.sizeimage {
        0 => format.frame_size(),
        size => size as usize,
    };
    // guvcview asks for >=3 capture buffers; v4l2loopback's default
    // max_buffers=2 makes VIDIOC_QUERYBUF fail with EINVAL on the reader.
    if let Some(max_buffers) = max_buffers_param()
        && max_buffers < 3
    {
        tracing::warn!(
            max_buffers,
            "v4l2loopback max_buffers is below 3; guvcview will fail to start a stream. Reload with: sudo modprobe -r v4l2loopback && sudo modprobe v4l2loopback exclusive_caps=1 max_buffers=8 card_label=Shuttercast"
        );
    }

    // NV12 MMAP streaming avoids an NV12->YUYV conversion; the single pixel
    // copy into the mmap ring remains. YUYV keeps the v1 write() path.
    let mode = if format.pixel == PixelFormat::Nv12
        && capability.capabilities & V4L2_CAP_STREAMING != 0
    {
        let mut state = MmapState::default();
        match state.start(file.as_raw_fd()) {
            Ok(()) => {
                tracing::info!(device = %shown, ?format, size, "NV12 MMAP streaming ready");
                IoMode::Mmap(state)
            }
            Err(error) => {
                tracing::warn!(device = %shown, %error, "NV12 MMAP setup failed; using write()");
                IoMode::Write
            }
        }
    } else {
        IoMode::Write
    };
    tracing::info!(device = %shown, ?format, size, "virtual camera ready");
    Ok(Box::new(Loopback {
        file,
        format,
        size,
        mode,
        closed: false,
    }))
}

/// Reads v4l2loopback's `max_buffers` module parameter, if exposed.
fn max_buffers_param() -> Option<u32> {
    std::fs::read_to_string("/sys/module/v4l2loopback/parameters/max_buffers")
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

pub fn hint() -> Option<String> {
    match devices() {
        Ok(found) if !found.is_empty() => None,
        _ if Path::new("/sys/module/v4l2loopback").exists() => Some(
            "create a loopback device with: sudo v4l2loopback-ctl -a -n Shuttercast max_buffers=8 (guvcview needs >=3 buffers)".to_string(),
        ),
        _ => Some(
            "load the kernel module with: sudo modprobe v4l2loopback exclusive_caps=1 max_buffers=8 card_label=Shuttercast (guvcview needs >=3 buffers)"
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PixelFormat;

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        assert_eq!(std::mem::size_of::<V4l2Capability>(), 104);
        assert_eq!(std::mem::size_of::<V4l2Format>(), 208);
        assert_eq!(std::mem::size_of::<V4l2PixFormat>(), 48);
        assert_eq!(std::mem::size_of::<V4l2RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<V4l2Timecode>(), 16);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<V4l2Buffer>(), 88);
        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(V4L2_CAP_VIDEO_OUTPUT, 0x2);
        assert_eq!(V4L2_CAP_STREAMING, 1 << 26);
        assert_eq!(VIDIOC_S_FMT, 0xC0D0_5605);
        assert_eq!(VIDIOC_REQBUFS, 0xC014_5608);
        assert_eq!(VIDIOC_QUERYBUF, 0xC058_5609);
        assert_eq!(VIDIOC_QBUF, 0xC058_560F);
        assert_eq!(VIDIOC_DQBUF, 0xC058_5611);
        assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
        assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
    }

    #[test]
    fn fourcc_tags_match_v4l2_pixel_formats() {
        assert_eq!(fourcc(b"YUYV"), 0x5659_5559);
        assert_eq!(fourcc(b"NV12"), 0x3231_564E);
        assert_eq!(pixelformat(PixelFormat::Yuyv), 0x5659_5559);
        assert_eq!(pixelformat(PixelFormat::Nv12), 0x3231_564E);
    }

    #[test]
    fn format_requests_carry_the_geometry_and_pixel_format() {
        let yuyv = request_format(Format::new(1280, 720));
        assert_eq!(yuyv.kind, V4L2_BUF_TYPE_VIDEO_OUTPUT);
        let pix = read_format(&yuyv);
        assert_eq!(pix.width, 1280);
        assert_eq!(pix.height, 720);
        assert_eq!(pix.pixelformat, fourcc(b"YUYV"));
        assert_eq!(pix.field, V4L2_FIELD_NONE);
        assert_eq!(pix.sizeimage, 0);

        let nv12 = request_format(Format::nv12(1280, 720));
        let pix = read_format(&nv12);
        assert_eq!(pix.width, 1280);
        assert_eq!(pix.height, 720);
        assert_eq!(pix.pixelformat, fourcc(b"NV12"));
    }

    #[test]
    fn driver_names_are_read_up_to_the_terminator() {
        let mut driver = [0u8; 16];
        driver[..12].copy_from_slice(b"v4l2loopback");
        assert_eq!(text(&driver), "v4l2loopback");
        assert_eq!(text(b" padded \0rest"), "padded");
        assert_eq!(text(b""), "");
    }

    #[test]
    fn loopback_driver_matches_with_or_without_space() {
        assert!(is_loopback_driver("v4l2loopback"));
        assert!(is_loopback_driver("v4l2 loopback"));
        assert!(is_loopback_driver("V4L2 LOOPBACK"));
        assert!(!is_loopback_driver("uvcvideo"));
        assert!(!is_loopback_driver(""));
    }

    #[test]
    fn mmap_start_fails_cleanly_on_a_non_v4l2_fd() {
        let path = std::env::temp_dir().join("shuttercast-vcam-mmap-probe");
        let file = File::create(&path).unwrap();
        let mut state = MmapState::default();
        assert!(state.start(file.as_raw_fd()).is_err());
        assert!(state.maps.is_empty());
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn close_is_idempotent() {
        let format = Format::nv12(640, 480);
        let path = std::env::temp_dir().join("shuttercast-vcam-close.yuv");
        let file = File::create(&path).unwrap();
        let mut camera = Loopback {
            file,
            format,
            size: format.frame_size(),
            mode: IoMode::Write,
            closed: false,
        };
        assert_eq!(camera.format(), format);
        assert!(camera.close().is_ok());
        assert!(camera.close().is_ok());
        let frame = vec![0u8; format.frame_size()];
        assert!(!camera.write(&frame).unwrap());
        drop(camera);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_device_list_is_empty_without_loopback_devices() {
        for device in devices().unwrap() {
            assert!(device.id.parse::<u32>().is_ok());
            assert!(!device.name.is_empty());
            assert!(device.supports(PixelFormat::Yuyv));
            assert!(device.supports(PixelFormat::Nv12));
        }
    }

    #[test]
    fn opening_an_unknown_device_fails() {
        let error = open("not-a-number", Format::new(640, 480)).err().unwrap();
        assert!(matches!(error, Error::NotFound(_)));
        let far = u32::MAX.to_string();
        let error = open(&far, Format::new(640, 480)).err().unwrap();
        assert!(matches!(error, Error::Io(_)));
    }

    #[test]
    fn frame_sizes_are_validated() {
        let format = Format::new(640, 480);
        assert_eq!(format.pixel, PixelFormat::Yuyv);
        let path = std::env::temp_dir().join("shuttercast-vcam-frame-size.yuyv");
        let file = File::create(&path).unwrap();
        let mut camera = Loopback {
            file,
            format,
            size: format.frame_size(),
            mode: IoMode::Write,
            closed: false,
        };
        let error = camera.write(&[0u8; 10]).err().unwrap();
        assert!(matches!(
            error,
            Error::FrameSize {
                got: 10,
                expected: 614_400
            }
        ));
        drop(camera);
        let _ = std::fs::remove_file(&path);
    }
}
