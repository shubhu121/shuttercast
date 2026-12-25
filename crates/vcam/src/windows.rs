use std::ffi::c_void;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL, E_POINTER, ERROR_SUCCESS, S_OK,
};
use windows::Win32::Media::KernelStreaming::{KSCAMERAPROFILE_Legacy, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::MFSampleExtension_Token;
use windows::Win32::Media::MediaFoundation::MFShutdown;
use windows::Win32::Media::MediaFoundation::MFStartup;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFActivate_Impl, IMFAsyncCallback, IMFAsyncResult, IMFAttributes,
    IMFAttributes_Impl, IMFGetService, IMFGetService_Impl, IMFMediaEvent,
    IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource, IMFMediaSource_Impl,
    IMFMediaSourceEx, IMFMediaSourceEx_Impl, IMFMediaStream_Impl, IMFMediaStream2,
    IMFMediaStream2_Impl, IMFMediaType, IMFPresentationDescriptor, IMFSample, IMFStreamDescriptor,
    IMFVirtualCamera, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEMediaSample, MENewStream,
    MESourceStarted, MESourceStopped, MEStreamStarted, MEStreamStopped, MEUpdatedStream,
    MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE, MF_DEVICEMFT_SENSORPROFILE_COLLECTION,
    MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MF_DEVICESTREAM_FRAMESERVER_SHARED,
    MF_DEVICESTREAM_STREAM_CATEGORY, MF_DEVICESTREAM_STREAM_ID, MF_E_INVALID_STATE_TRANSITION,
    MF_E_INVALIDREQUEST, MF_E_NOT_FOUND, MF_E_SHUTDOWN, MF_E_UNSUPPORTED_SERVICE,
    MF_E_UNSUPPORTED_TIME_FORMAT, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_STREAM_STATE,
    MF_STREAM_STATE_PAUSED, MF_STREAM_STATE_RUNNING, MF_STREAM_STATE_STOPPED, MF_VERSION,
    MFCreateAttributes, MFCreateEventQueue, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreatePresentationDescriptor, MFCreateSample, MFCreateSensorProfile,
    MFCreateSensorProfileCollection, MFCreateStreamDescriptor, MFCreateVirtualCamera,
};
use windows::Win32::Media::MediaFoundation::{
    MFFrameSourceTypes_Color, MFMEDIASOURCE_IS_LIVE, MFMediaType_Video, MFVideoFormat_YUY2,
    MFVideoInterlace_Progressive, MFVirtualCameraAccess_AllUsers, MFVirtualCameraLifetime_Session,
    MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoInitializeEx, CoRegisterClassObject,
    CoRevokeClassObject, CoUninitialize, IClassFactory, IClassFactory_Impl, REGCLS_MULTIPLEUSE,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{BOOL, ComObject, GUID, IUnknown, Interface, PCWSTR, PWSTR, Ref, implement, w};

use crate::{Device, Error, Format, PixelFormat, Result, VirtualCamera};

const CAMERA_ID: &str = "mf";
const FRIENDLY_NAME: &str = "Shuttercast";
const MIN_BUILD: u32 = 22000;
const STREAM_ID: u32 = 0;
const FRAME_RATE: u32 = 30;
const SAMPLE_DURATION: i64 = 10_000_000 / FRAME_RATE as i64;
const CAMERA_CLSID: GUID = GUID::from_u128(0xE7A0F6D1_5C3B_4E92_8D74_1B9A6C2F4E30);
const CAMERA_CLSID_TEXT: PCWSTR = w!("{E7A0F6D1-5C3B-4E92-8D74-1B9A6C2F4E30}");
const NULL_GUID: GUID = GUID::zeroed();

struct Com<T: Interface>(T);

impl<T: Interface> Com<T> {
    fn new(value: T) -> Self {
        Self(value)
    }
}

unsafe impl<T: Interface> Send for Com<T> {}
unsafe impl<T: Interface> Sync for Com<T> {}

impl<T: Interface> Deref for Com<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Interface> Clone for Com<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn pack(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

fn with_mf<T>(work: impl FnOnce() -> windows::core::Result<T>) -> windows::core::Result<T> {
    unsafe { MFStartup(MF_VERSION, 0)? };
    let result = work();
    unsafe {
        MFShutdown().ok();
    }
    result
}

fn new_attributes(capacity: u32) -> windows::core::Result<IMFAttributes> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, capacity)? };
    attributes.ok_or_else(|| windows::core::Error::from(E_POINTER))
}

struct Shared {
    format: Format,
    frame_size: usize,
    clock: Instant,
    blank: Arc<[u8]>,
    slot: Mutex<Slot>,
}

struct Slot {
    frame: Option<Arc<[u8]>>,
    timestamp: i64,
    fresh: bool,
}

impl Shared {
    fn new(format: Format) -> Self {
        let frame_size = format.frame_size();
        Self {
            format,
            frame_size,
            clock: Instant::now(),
            blank: vec![0u8; frame_size].into(),
            slot: Mutex::new(Slot {
                frame: None,
                timestamp: 0,
                fresh: false,
            }),
        }
    }

    fn now(&self) -> i64 {
        ((self.clock.elapsed().as_nanos() / 100).min(i64::MAX as u128)) as i64
    }

    fn publish(&self, frame: &[u8]) -> bool {
        let timestamp = self.now();
        let data: Arc<[u8]> = frame.into();
        let mut slot = lock(&self.slot);
        let replaced = slot.fresh;
        slot.frame = Some(data);
        slot.timestamp = timestamp;
        slot.fresh = true;
        !replaced
    }

    fn take(&self) -> (Arc<[u8]>, i64) {
        let mut slot = lock(&self.slot);
        slot.fresh = false;
        match &slot.frame {
            Some(frame) => (frame.clone(), slot.timestamp),
            None => (self.blank.clone(), self.now()),
        }
    }
}

fn build_media_type(format: Format) -> windows::core::Result<Com<IMFMediaType>> {
    let media_type = unsafe { MFCreateMediaType()? };
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_YUY2)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(format.width, format.height))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack(FRAME_RATE, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, format.width.saturating_mul(2))?;
        let bitrate = format
            .width
            .saturating_mul(format.height)
            .saturating_mul(2)
            .saturating_mul(8)
            .saturating_mul(FRAME_RATE);
        media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
    }
    Ok(Com::new(media_type))
}

fn build_stream_descriptor(
    media_type: IMFMediaType,
) -> windows::core::Result<Com<IMFStreamDescriptor>> {
    let media_types = [Some(media_type)];
    let descriptor = unsafe { MFCreateStreamDescriptor(STREAM_ID, &media_types)? };
    unsafe {
        descriptor.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        descriptor.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, STREAM_ID)?;
        descriptor.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        descriptor.SetUINT32(
            &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
            MFFrameSourceTypes_Color.0 as u32,
        )?;
        let handler = descriptor.GetMediaTypeHandler()?;
        handler.SetCurrentMediaType(&media_types[0].clone().unwrap())?;
    }
    Ok(Com::new(descriptor))
}

fn build_sample(
    frame: &[u8],
    timestamp: i64,
    frame_size: usize,
) -> windows::core::Result<IMFSample> {
    let length = frame.len().min(frame_size);
    unsafe {
        let buffer = MFCreateMemoryBuffer(frame_size as u32)?;
        let mut target: *mut u8 = std::ptr::null_mut();
        buffer.Lock(&mut target, None, None)?;
        if !target.is_null() && length > 0 {
            std::ptr::copy_nonoverlapping(frame.as_ptr(), target, length);
        }
        buffer.Unlock()?;
        buffer.SetCurrentLength(length as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        sample.SetSampleDuration(SAMPLE_DURATION)?;
        Ok(sample)
    }
}

#[implement(IClassFactory)]
struct ClassFactory {
    shared: Arc<Shared>,
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if punkouter.as_ref().is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let attributes = new_attributes(8)?;
        let activate = ComObject::new(Activate {
            attributes: Com::new(attributes),
            shared: self.shared.clone(),
        });
        let unknown: IUnknown = activate.into_interface::<IMFActivate>().into();
        unsafe {
            (Interface::vtable(&unknown).QueryInterface)(
                Interface::as_raw(&unknown),
                riid,
                ppvobject,
            )
        }
        .ok()
    }

    fn LockServer(&self, _flock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(IMFActivate)]
struct Activate {
    attributes: Com<IMFAttributes>,
    shared: Arc<Shared>,
}

impl IMFActivate_Impl for Activate_Impl {
    fn ActivateObject(
        &self,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        let source = with_mf(|| create_source(&self.shared, &self.attributes.0))?;
        let unknown: IUnknown = source.to_interface::<IMFMediaSourceEx>().into();
        unsafe {
            (Interface::vtable(&unknown).QueryInterface)(Interface::as_raw(&unknown), riid, ppv)
        }
        .ok()
    }

    fn ShutdownObject(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn DetachObject(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

impl IMFAttributes_Impl for Activate_Impl {
    fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).GetItem)(Interface::as_raw(store), guidkey, pvalue) }
            .ok()
    }

    fn GetItemType(&self, guidkey: *const GUID) -> windows::core::Result<MF_ATTRIBUTE_TYPE> {
        unsafe { self.attributes.GetItemType(guidkey) }
    }

    fn CompareItem(
        &self,
        guidkey: *const GUID,
        value: *const PROPVARIANT,
    ) -> windows::core::Result<BOOL> {
        let store = &self.attributes.0;
        let mut result = BOOL(0);
        unsafe {
            (Interface::vtable(store).CompareItem)(
                Interface::as_raw(store),
                guidkey,
                value,
                &mut result,
            )
        }
        .ok()?;
        Ok(result)
    }

    fn Compare(
        &self,
        ptheirs: Ref<IMFAttributes>,
        matchtype: MF_ATTRIBUTES_MATCH_TYPE,
    ) -> windows::core::Result<BOOL> {
        let store = &self.attributes.0;
        let other = (*ptheirs)
            .as_ref()
            .map(|attributes| attributes.as_raw())
            .unwrap_or(std::ptr::null_mut());
        let mut result = BOOL(0);
        unsafe {
            (Interface::vtable(store).Compare)(
                Interface::as_raw(store),
                other,
                matchtype,
                &mut result,
            )
        }
        .ok()?;
        Ok(result)
    }

    fn GetUINT32(&self, guidkey: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetUINT32(guidkey) }
    }

    fn GetUINT64(&self, guidkey: *const GUID) -> windows::core::Result<u64> {
        unsafe { self.attributes.GetUINT64(guidkey) }
    }

    fn GetDouble(&self, guidkey: *const GUID) -> windows::core::Result<f64> {
        unsafe { self.attributes.GetDouble(guidkey) }
    }

    fn GetGUID(&self, guidkey: *const GUID) -> windows::core::Result<GUID> {
        unsafe { self.attributes.GetGUID(guidkey) }
    }

    fn GetStringLength(&self, guidkey: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetStringLength(guidkey) }
    }

    fn GetString(
        &self,
        guidkey: *const GUID,
        pwszvalue: PWSTR,
        cchbufsize: u32,
        pcchlength: *mut u32,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetString)(
                Interface::as_raw(store),
                guidkey,
                pwszvalue,
                cchbufsize,
                pcchlength,
            )
        }
        .ok()
    }

    fn GetAllocatedString(
        &self,
        guidkey: *const GUID,
        ppwszvalue: *mut PWSTR,
        pcchlength: *mut u32,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetAllocatedString)(
                Interface::as_raw(store),
                guidkey,
                ppwszvalue,
                pcchlength,
            )
        }
        .ok()
    }

    fn GetBlobSize(&self, guidkey: *const GUID) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetBlobSize(guidkey) }
    }

    fn GetBlob(
        &self,
        guidkey: *const GUID,
        pbuf: *mut u8,
        cbbufsize: u32,
        pcbblobsize: *mut u32,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetBlob)(
                Interface::as_raw(store),
                guidkey,
                pbuf,
                cbbufsize,
                pcbblobsize,
            )
        }
        .ok()
    }

    fn GetAllocatedBlob(
        &self,
        guidkey: *const GUID,
        ppbuf: *mut *mut u8,
        pcbsize: *mut u32,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetAllocatedBlob)(
                Interface::as_raw(store),
                guidkey,
                ppbuf,
                pcbsize,
            )
        }
        .ok()
    }

    fn GetUnknown(
        &self,
        guidkey: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetUnknown)(Interface::as_raw(store), guidkey, riid, ppv)
        }
        .ok()
    }

    fn SetItem(
        &self,
        guidkey: *const GUID,
        value: *const PROPVARIANT,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).SetItem)(Interface::as_raw(store), guidkey, value) }.ok()
    }

    fn DeleteItem(&self, guidkey: *const GUID) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).DeleteItem)(Interface::as_raw(store), guidkey) }.ok()
    }

    fn DeleteAllItems(&self) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).DeleteAllItems)(Interface::as_raw(store)) }.ok()
    }

    fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).SetUINT32)(Interface::as_raw(store), guidkey, unvalue) }
            .ok()
    }

    fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).SetUINT64)(Interface::as_raw(store), guidkey, unvalue) }
            .ok()
    }

    fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).SetDouble)(Interface::as_raw(store), guidkey, fvalue) }
            .ok()
    }

    fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).SetGUID)(Interface::as_raw(store), guidkey, guidvalue) }
            .ok()
    }

    fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).SetString)(Interface::as_raw(store), guidkey, *wszvalue)
        }
        .ok()
    }

    fn SetBlob(
        &self,
        guidkey: *const GUID,
        pbuf: *const u8,
        cbbufsize: u32,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).SetBlob)(Interface::as_raw(store), guidkey, pbuf, cbbufsize)
        }
        .ok()
    }

    fn SetUnknown(
        &self,
        guidkey: *const GUID,
        punknown: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        let unknown = (*punknown)
            .as_ref()
            .map(|value| value.as_raw())
            .unwrap_or(std::ptr::null_mut());
        unsafe { (Interface::vtable(store).SetUnknown)(Interface::as_raw(store), guidkey, unknown) }
            .ok()
    }

    fn LockStore(&self) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).LockStore)(Interface::as_raw(store)) }.ok()
    }

    fn UnlockStore(&self) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe { (Interface::vtable(store).UnlockStore)(Interface::as_raw(store)) }.ok()
    }

    fn GetCount(&self) -> windows::core::Result<u32> {
        unsafe { self.attributes.GetCount() }
    }

    fn GetItemByIndex(
        &self,
        unindex: u32,
        pguidkey: *mut GUID,
        pvalue: *mut PROPVARIANT,
    ) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        unsafe {
            (Interface::vtable(store).GetItemByIndex)(
                Interface::as_raw(store),
                unindex,
                pguidkey,
                pvalue,
            )
        }
        .ok()
    }

    fn CopyAllItems(&self, pdest: Ref<IMFAttributes>) -> windows::core::Result<()> {
        let store = &self.attributes.0;
        let destination = (*pdest)
            .as_ref()
            .map(|attributes| attributes.as_raw())
            .unwrap_or(std::ptr::null_mut());
        unsafe { (Interface::vtable(store).CopyAllItems)(Interface::as_raw(store), destination) }
            .ok()
    }
}

#[implement(IMFMediaStream2)]
struct Stream {
    shared: Arc<Shared>,
    queue: Com<IMFMediaEventQueue>,
    descriptor: Com<IMFStreamDescriptor>,
    shutdown: Arc<AtomicBool>,
    parent: Arc<Mutex<Option<Com<IMFMediaSource>>>>,
    state: Mutex<StreamState>,
}

struct StreamState {
    stream_state: MF_STREAM_STATE,
    selected: bool,
}

impl Stream {
    fn new(
        shared: Arc<Shared>,
        queue: IMFMediaEventQueue,
        descriptor: Com<IMFStreamDescriptor>,
        shutdown: Arc<AtomicBool>,
        parent: Arc<Mutex<Option<Com<IMFMediaSource>>>>,
    ) -> Self {
        Self {
            shared,
            queue: Com::new(queue),
            descriptor,
            shutdown,
            parent,
            state: Mutex::new(StreamState {
                stream_state: MF_STREAM_STATE_STOPPED,
                selected: false,
            }),
        }
    }

    fn ensure_active(&self) -> windows::core::Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            Err(MF_E_SHUTDOWN.into())
        } else {
            Ok(())
        }
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(
        &self,
        dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> windows::core::Result<IMFMediaEvent> {
        self.ensure_active()?;
        unsafe { self.queue.GetEvent(dwflags.0 as u32) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        unsafe {
            self.queue
                .BeginGetEvent((*pcallback).as_ref(), (*punkstate).as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> windows::core::Result<IMFMediaEvent> {
        self.ensure_active()?;
        unsafe { self.queue.EndGetEvent((*presult).as_ref()) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: windows::core::HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        unsafe {
            self.queue
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> windows::core::Result<IMFMediaSource> {
        self.ensure_active()?;
        let parent = lock(&self.parent);
        match parent.as_ref() {
            Some(source) => Ok(source.0.clone()),
            None => Err(MF_E_SHUTDOWN.into()),
        }
    }

    fn GetStreamDescriptor(&self) -> windows::core::Result<IMFStreamDescriptor> {
        self.ensure_active()?;
        Ok(self.descriptor.0.clone())
    }

    fn RequestSample(&self, ptoken: Ref<IUnknown>) -> windows::core::Result<()> {
        self.ensure_active()?;
        let running = {
            let state = lock(&self.state);
            state.stream_state == MF_STREAM_STATE_RUNNING && state.selected
        };
        if !running {
            return Err(MF_E_INVALIDREQUEST.into());
        }
        let token = ptoken.cloned();
        let (frame, timestamp) = self.shared.take();
        let frame_size = self.shared.frame_size;
        let queue = self.queue.0.clone();
        with_mf(|| {
            let sample = build_sample(&frame, timestamp, frame_size)?;
            if let Some(token) = token {
                unsafe { sample.SetUnknown(&MFSampleExtension_Token, &token)? };
            }
            unsafe { queue.QueueEventParamUnk(MEMediaSample.0 as u32, &NULL_GUID, S_OK, &sample) }
        })
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> windows::core::Result<()> {
        self.ensure_active()?;
        let mut state = lock(&self.state);
        if state.stream_state == value {
            return Ok(());
        }
        if value == MF_STREAM_STATE_RUNNING {
            state.stream_state = value;
            state.selected = true;
            return Ok(());
        }
        if value == MF_STREAM_STATE_PAUSED {
            if state.stream_state != MF_STREAM_STATE_RUNNING {
                return Err(MF_E_INVALID_STATE_TRANSITION.into());
            }
            state.stream_state = value;
            return Ok(());
        }
        if value == MF_STREAM_STATE_STOPPED {
            state.stream_state = value;
            state.selected = false;
            return Ok(());
        }
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn GetStreamState(&self) -> windows::core::Result<MF_STREAM_STATE> {
        self.ensure_active()?;
        Ok(lock(&self.state).stream_state)
    }
}

#[implement(IMFMediaSourceEx, IMFGetService)]
struct Source {
    queue: Com<IMFMediaEventQueue>,
    attributes: Com<IMFAttributes>,
    presentation: Com<IMFPresentationDescriptor>,
    stream: Com<IMFMediaStream2>,
    stream_attributes: Com<IMFAttributes>,
    stream_queue: Com<IMFMediaEventQueue>,
    shutdown: Arc<AtomicBool>,
    started: AtomicBool,
    parent: Arc<Mutex<Option<Com<IMFMediaSource>>>>,
}

impl Source {
    fn new(
        queue: IMFMediaEventQueue,
        attributes: IMFAttributes,
        extra: &IMFAttributes,
        stream: IMFMediaStream2,
        descriptor: &Com<IMFStreamDescriptor>,
        stream_attributes: IMFAttributes,
        stream_queue: IMFMediaEventQueue,
        shutdown: Arc<AtomicBool>,
        parent: Arc<Mutex<Option<Com<IMFMediaSource>>>>,
    ) -> windows::core::Result<Self> {
        unsafe {
            extra.CopyAllItems(&attributes)?;
            let collection = MFCreateSensorProfileCollection()?;
            let legacy = MFCreateSensorProfile(&KSCAMERAPROFILE_Legacy, 0, None::<&PCWSTR>)?;
            legacy.AddProfileFilter(STREAM_ID, w!("((RES==;FRT<=30,1;SUT==))"))?;
            collection.AddProfile(&legacy)?;
            attributes.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &collection)?;
        }
        let descriptors = [Some(descriptor.0.clone())];
        let presentation = unsafe { MFCreatePresentationDescriptor(Some(&descriptors))? };
        unsafe { presentation.SelectStream(0)? };
        Ok(Self {
            queue: Com::new(queue),
            attributes: Com::new(attributes),
            presentation: Com::new(presentation),
            stream: Com::new(stream),
            stream_attributes: Com::new(stream_attributes),
            stream_queue: Com::new(stream_queue),
            shutdown,
            started: AtomicBool::new(false),
            parent,
        })
    }

    fn ensure_active(&self) -> windows::core::Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            Err(MF_E_SHUTDOWN.into())
        } else {
            Ok(())
        }
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
    fn GetEvent(
        &self,
        dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> windows::core::Result<IMFMediaEvent> {
        self.ensure_active()?;
        unsafe { self.queue.GetEvent(dwflags.0 as u32) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        unsafe {
            self.queue
                .BeginGetEvent((*pcallback).as_ref(), (*punkstate).as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> windows::core::Result<IMFMediaEvent> {
        self.ensure_active()?;
        unsafe { self.queue.EndGetEvent((*presult).as_ref()) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: windows::core::HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        unsafe {
            self.queue
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> windows::core::Result<u32> {
        self.ensure_active()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> windows::core::Result<IMFPresentationDescriptor> {
        self.ensure_active()?;
        unsafe { IMFPresentationDescriptor::Clone(&self.presentation.0) }
    }

    fn Start(
        &self,
        ppresentationdescriptor: Ref<IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        _pvarstartposition: *const PROPVARIANT,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        if !pguidtimeformat.is_null() && unsafe { *pguidtimeformat } != NULL_GUID {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }
        let presentation = ppresentationdescriptor
            .as_ref()
            .ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let count = unsafe { presentation.GetStreamDescriptorCount()? };
        if count != 1 {
            return Err(E_INVALIDARG.into());
        }
        let mut selected = BOOL(0);
        let mut descriptor = None;
        unsafe { presentation.GetStreamDescriptorByIndex(0, &mut selected, &mut descriptor)? };
        let descriptor = descriptor.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        if unsafe { descriptor.GetStreamIdentifier()? } != STREAM_ID {
            return Err(MF_E_NOT_FOUND.into());
        }
        let running = unsafe { self.stream.GetStreamState()? } == MF_STREAM_STATE_RUNNING;
        unsafe {
            if selected.0 != 0 {
                self.presentation.SelectStream(0)?;
                let event = if running {
                    MEUpdatedStream
                } else {
                    MENewStream
                };
                self.queue
                    .QueueEventParamUnk(event.0 as u32, &NULL_GUID, S_OK, &self.stream.0)?;
                self.stream.SetStreamState(MF_STREAM_STATE_RUNNING)?;
                self.stream.QueueEvent(
                    MEStreamStarted.0 as u32,
                    &NULL_GUID,
                    S_OK,
                    std::ptr::null(),
                )?;
            } else {
                self.presentation.DeselectStream(0)?;
                self.stream.SetStreamState(MF_STREAM_STATE_STOPPED)?;
                self.stream.QueueEvent(
                    MEStreamStopped.0 as u32,
                    &NULL_GUID,
                    S_OK,
                    std::ptr::null(),
                )?;
            }
            self.queue.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &NULL_GUID,
                S_OK,
                std::ptr::null(),
            )?;
        }
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    fn Stop(&self) -> windows::core::Result<()> {
        self.ensure_active()?;
        if !self.started.swap(false, Ordering::AcqRel) {
            return Err(MF_E_INVALID_STATE_TRANSITION.into());
        }
        unsafe {
            self.stream.SetStreamState(MF_STREAM_STATE_STOPPED)?;
            self.stream
                .QueueEvent(MEStreamStopped.0 as u32, &NULL_GUID, S_OK, std::ptr::null())?;
            self.presentation.DeselectStream(0)?;
            self.queue.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &NULL_GUID,
                S_OK,
                std::ptr::null(),
            )?;
        }
        Ok(())
    }

    fn Pause(&self) -> windows::core::Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> windows::core::Result<()> {
        self.shutdown.store(true, Ordering::Release);
        self.started.store(false, Ordering::Release);
        *lock(&self.parent) = None;
        unsafe {
            self.stream.SetStreamState(MF_STREAM_STATE_STOPPED).ok();
            self.stream_queue.Shutdown().ok();
            self.queue.Shutdown().ok();
        }
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> windows::core::Result<IMFAttributes> {
        self.ensure_active()?;
        Ok(self.attributes.0.clone())
    }

    fn GetStreamAttributes(&self, dwstreamidentifier: u32) -> windows::core::Result<IMFAttributes> {
        self.ensure_active()?;
        if dwstreamidentifier != STREAM_ID {
            return Err(MF_E_NOT_FOUND.into());
        }
        Ok(self.stream_attributes.0.clone())
    }

    fn SetD3DManager(&self, _pmanager: Ref<IUnknown>) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(
        &self,
        _guidservice: *const GUID,
        _riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        self.ensure_active()?;
        if ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppvobject = std::ptr::null_mut() };
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

fn create_source(
    shared: &Arc<Shared>,
    extra: &IMFAttributes,
) -> windows::core::Result<ComObject<Source>> {
    let media_type = build_media_type(shared.format)?;
    let descriptor = build_stream_descriptor(media_type.0.clone())?;
    let stream_queue = unsafe { MFCreateEventQueue()? };
    let source_queue = unsafe { MFCreateEventQueue()? };
    let attributes = new_attributes(8)?;
    let stream_attributes = new_attributes(4)?;
    unsafe {
        stream_attributes.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        stream_attributes.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, STREAM_ID)?;
        stream_attributes.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        stream_attributes.SetUINT32(
            &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
            MFFrameSourceTypes_Color.0 as u32,
        )?;
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    let parent = Arc::new(Mutex::new(None));
    let stream = ComObject::new(Stream::new(
        shared.clone(),
        stream_queue,
        descriptor.clone(),
        shutdown.clone(),
        parent.clone(),
    ));
    let stream_interface: IMFMediaStream2 = stream.to_interface();
    let source = Source::new(
        source_queue,
        attributes,
        extra,
        stream_interface,
        &descriptor,
        stream_attributes,
        unsafe { MFCreateEventQueue()? },
        shutdown,
        parent.clone(),
    )?;
    let source_object = ComObject::new(source);
    let parent_source: IMFMediaSource = source_object.to_interface::<IMFMediaSourceEx>().into();
    *lock(&parent) = Some(Com::new(parent_source));
    Ok(source_object)
}

fn create_camera() -> std::result::Result<IMFVirtualCamera, String> {
    let camera = unsafe {
        MFCreateVirtualCamera(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_AllUsers,
            w!("Shuttercast"),
            CAMERA_CLSID_TEXT,
            None::<&[GUID]>,
        )
    }
    .map_err(|error| format!("MFCreateVirtualCamera failed: {error}"))?;
    if let Err(error) = unsafe { camera.Start(None::<&IMFAsyncCallback>) } {
        unsafe {
            camera.Shutdown().ok();
        }
        return Err(format!("IMFVirtualCamera::Start failed: {error}"));
    }
    Ok(camera)
}

fn keep_camera(
    shared: Arc<Shared>,
    ready: SyncSender<std::result::Result<(), String>>,
    stop: Receiver<()>,
) -> std::result::Result<(), String> {
    let factory: IClassFactory = ComObject::new(ClassFactory { shared }).into_interface();
    let cookie = match unsafe {
        CoRegisterClassObject(
            &CAMERA_CLSID,
            &factory,
            CLSCTX_LOCAL_SERVER,
            REGCLS_MULTIPLEUSE,
        )
    } {
        Ok(cookie) => cookie,
        Err(error) => {
            let message = format!("CoRegisterClassObject failed: {error}");
            let _ = ready.send(Err(message.clone()));
            return Err(message);
        }
    };
    let camera = match create_camera() {
        Ok(camera) => camera,
        Err(message) => {
            unsafe {
                CoRevokeClassObject(cookie).ok();
            }
            let _ = ready.send(Err(message.clone()));
            return Err(message);
        }
    };
    if ready.send(Ok(())).is_err() {
        unsafe {
            camera.Stop().ok();
            camera.Remove().ok();
            camera.Shutdown().ok();
            CoRevokeClassObject(cookie).ok();
        }
        return Err("the virtual camera was closed during startup".to_string());
    }
    let _ = stop.recv();
    let mut error = None;
    unsafe {
        camera.Stop().ok();
        if let Err(failure) = camera.Remove() {
            error = Some(format!("IMFVirtualCamera::Remove failed: {failure}"));
        }
        if let Err(failure) = camera.Shutdown() {
            let message = format!("IMFVirtualCamera::Shutdown failed: {failure}");
            if error.is_none() {
                error = Some(message);
            }
        }
    }
    drop(camera);
    if let Err(failure) = unsafe { CoRevokeClassObject(cookie) } {
        let message = format!("CoRevokeClassObject failed: {failure}");
        if error.is_none() {
            error = Some(message);
        }
    }
    drop(factory);
    match error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn worker_main(
    shared: Arc<Shared>,
    ready: SyncSender<std::result::Result<(), String>>,
    stop: Receiver<()>,
) -> std::result::Result<(), String> {
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        let message = format!("CoInitializeEx failed: {error}");
        let _ = ready.send(Err(message.clone()));
        return Err(message);
    }
    if let Err(error) = unsafe { MFStartup(MF_VERSION, 0) } {
        unsafe {
            CoUninitialize();
        }
        let message = format!("MFStartup failed: {error}");
        let _ = ready.send(Err(message.clone()));
        return Err(message);
    }
    let result = keep_camera(shared, ready, stop);
    unsafe {
        MFShutdown().ok();
        CoUninitialize();
    }
    result
}

struct Worker {
    sender: Option<Sender<()>>,
    join: Option<JoinHandle<()>>,
    failure: Arc<Mutex<Option<String>>>,
}

impl Worker {
    fn stop(&mut self) -> Result<()> {
        self.sender.take();
        let joined = match self.join.take() {
            Some(join) => join
                .join()
                .map_err(|_| Error::Platform("the virtual camera worker panicked".to_string())),
            None => Ok(()),
        };
        if let Some(message) = lock(&self.failure).take() {
            return Err(Error::Platform(message));
        }
        joined
    }
}

struct WindowsCamera {
    format: Format,
    frame_size: usize,
    shared: Arc<Shared>,
    worker: Option<Worker>,
}

impl VirtualCamera for WindowsCamera {
    fn format(&self) -> Format {
        self.format
    }

    fn write(&mut self, frame: &[u8]) -> Result<bool> {
        if frame.len() != self.frame_size {
            return Err(Error::FrameSize {
                got: frame.len(),
                expected: self.frame_size,
            });
        }
        if self.worker.is_none() {
            return Err(Error::Platform("the virtual camera is closed".to_string()));
        }
        Ok(self.shared.publish(frame))
    }

    fn close(&mut self) -> Result<()> {
        let Some(worker) = self.worker.as_mut() else {
            return Ok(());
        };
        let result = worker.stop();
        self.worker = None;
        result
    }
}

impl Drop for WindowsCamera {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn build_number() -> Option<u32> {
    let mut buffer = [0u16; 32];
    let mut size = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
        .trim()
        .parse::<u32>()
        .ok()
}

fn supported() -> bool {
    build_number().is_some_and(|build| build >= MIN_BUILD)
}

pub fn devices() -> Result<Vec<Device>> {
    if supported() {
        Ok(vec![Device {
            id: CAMERA_ID.to_string(),
            name: FRIENDLY_NAME.to_string(),
        }])
    } else {
        Ok(Vec::new())
    }
}

pub fn formats(_id: &str) -> &'static [PixelFormat] {
    &[PixelFormat::Yuyv]
}

pub fn open(id: &str, format: Format) -> Result<Box<dyn VirtualCamera>> {
    if id != CAMERA_ID {
        return Err(Error::NotFound(id.to_string()));
    }
    if format.pixel != PixelFormat::Yuyv {
        return Err(Error::FormatRejected(
            format.width,
            format.height,
            format.pixel,
        ));
    }
    let build = build_number();
    if !build.is_some_and(|build| build >= MIN_BUILD) {
        let reason = match build {
            Some(build) => format!("Windows build {build}"),
            None => "this Windows version".to_string(),
        };
        return Err(Error::Unsupported(reason));
    }
    let frame_size = format.frame_size();
    if format.width == 0 || format.height == 0 || frame_size == 0 || frame_size > u32::MAX as usize
    {
        return Err(Error::Platform(format!(
            "the Media Foundation virtual camera cannot carry {}x{} frames",
            format.width, format.height
        )));
    }
    let shared = Arc::new(Shared::new(format));
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(), String>>(1);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let failure = Arc::new(Mutex::new(None));
    let worker_shared = shared.clone();
    let worker_failure = failure.clone();
    let join = thread::Builder::new()
        .name("shuttercast-vcam".to_string())
        .spawn(move || {
            if let Err(message) = worker_main(worker_shared, ready_tx, stop_rx) {
                *lock(&worker_failure) = Some(message);
            }
        })
        .map_err(Error::Io)?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(WindowsCamera {
            format,
            frame_size,
            shared,
            worker: Some(Worker {
                sender: Some(stop_tx),
                join: Some(join),
                failure,
            }),
        })),
        Ok(Err(message)) => {
            let _ = join.join();
            Err(Error::Platform(message))
        }
        Err(_) => {
            let _ = join.join();
            let message = lock(&failure).take().unwrap_or_else(|| {
                "the virtual camera worker exited before reporting ready".to_string()
            });
            Err(Error::Platform(message))
        }
    }
}

pub fn hint() -> Option<String> {
    if supported() {
        None
    } else {
        let build = build_number();
        let detail = match build {
            Some(build) => format!("this system reports Windows build {build}"),
            None => "the Windows build number could not be read".to_string(),
        };
        Some(format!(
            "the Shuttercast virtual camera needs Windows 11 (build {MIN_BUILD} or newer); {detail}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_is_idempotent() {
        let format = Format::new(640, 360);
        let mut camera = WindowsCamera {
            format,
            frame_size: format.frame_size(),
            shared: Arc::new(Shared::new(format)),
            worker: None,
        };
        assert!(camera.close().is_ok());
        assert!(camera.close().is_ok());
        assert_eq!(camera.format().pixel, PixelFormat::Yuyv);
    }
}
