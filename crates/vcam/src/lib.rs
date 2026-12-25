#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
use unsupported as backend;
#[cfg(target_os = "windows")]
use windows as backend;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("virtual camera {0} was not found")]
    NotFound(String),
    #[error("{0} is not a virtual camera")]
    NotVirtual(String),
    #[error("the virtual camera rejected {0}x{1} {2:?}")]
    FormatRejected(u32, u32, PixelFormat),
    #[error("a frame of {got} bytes does not match the negotiated size of {expected} bytes")]
    FrameSize { got: usize, expected: usize },
    #[error("virtual cameras are not supported on {0} yet")]
    Unsupported(String),
    #[error("{0}")]
    Platform(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Yuyv,
    Nv12,
}

impl PixelFormat {
    /// Integer numerator of the bytes-per-pixel ratio: 2 for YUYV, 3 for NV12
    /// (which is 3/2 bytes per pixel; see [`PixelFormat::frame_size`]).
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Yuyv => 2,
            PixelFormat::Nv12 => 3,
        }
    }

    /// Byte size of one frame. NV12 requires even dimensions and uses `w*h*3/2`;
    /// invalid geometry returns 0.
    pub fn frame_size(self, width: u32, height: u32) -> usize {
        let Some(area) = (width as usize).checked_mul(height as usize) else {
            return 0;
        };
        match self {
            PixelFormat::Yuyv => area.saturating_mul(2),
            PixelFormat::Nv12 if width.is_multiple_of(2) && height.is_multiple_of(2) => {
                (area / 2).saturating_mul(3)
            }
            PixelFormat::Nv12 => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub pixel: PixelFormat,
}

impl Format {
    /// Default v1 format (YUYV).
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixel: PixelFormat::Yuyv,
        }
    }

    /// Semi-planar Y/CbCr 4:2:0 (NV12) format; requires even dimensions.
    pub fn nv12(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixel: PixelFormat::Nv12,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0 && self.frame_size() > 0
    }

    pub fn frame_size(&self) -> usize {
        self.pixel.frame_size(self.width, self.height)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

impl Device {
    /// Pixel formats advertised for this device by the active backend.
    pub fn formats(&self) -> &'static [PixelFormat] {
        backend::formats(&self.id)
    }

    pub fn supports(&self, pixel: PixelFormat) -> bool {
        self.formats().contains(&pixel)
    }
}

pub trait VirtualCamera: Send {
    fn format(&self) -> Format;

    fn write(&mut self, frame: &[u8]) -> Result<bool>;

    fn close(&mut self) -> Result<()>;
}

pub fn devices() -> Result<Vec<Device>> {
    backend::devices()
}

pub fn open(device: &Device, format: Format) -> Result<Box<dyn VirtualCamera>> {
    backend::open(&device.id, format)
}

pub fn hint() -> Option<String> {
    backend::hint()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_size_follows_the_format() {
        assert_eq!(Format::new(1280, 720).frame_size(), 1280 * 720 * 2);
        assert_eq!(Format::new(640, 480).pixel, PixelFormat::Yuyv);
        assert_eq!(PixelFormat::Yuyv.bytes_per_pixel(), 2);
    }

    #[test]
    fn nv12_frame_size_requires_even_dimensions() {
        assert_eq!(PixelFormat::Nv12.bytes_per_pixel(), 3);
        assert_eq!(PixelFormat::Nv12.frame_size(1280, 720), 1280 * 720 * 3 / 2);
        assert_eq!(Format::nv12(640, 480).frame_size(), 640 * 480 * 3 / 2);
        assert_eq!(Format::nv12(640, 480).pixel, PixelFormat::Nv12);
        assert_eq!(PixelFormat::Nv12.frame_size(641, 480), 0);
        assert_eq!(PixelFormat::Nv12.frame_size(640, 481), 0);
        assert!(!Format::nv12(641, 480).is_valid());
        assert!(Format::nv12(640, 480).is_valid());
        assert!(Format::new(640, 480).is_valid());
        assert!(!Format::new(0, 480).is_valid());
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    #[test]
    fn other_platforms_report_no_devices() {
        assert!(devices().unwrap().is_empty());
        let error = open(
            &Device {
                id: "0".into(),
                name: "test".into(),
            },
            Format::new(640, 480),
        )
        .err()
        .unwrap();
        assert!(matches!(error, Error::Unsupported(_)));
    }
}
