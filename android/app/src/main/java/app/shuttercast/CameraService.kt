package app.shuttercast

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraConstrainedHighSpeedCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.CaptureResult
import android.hardware.camera2.TotalCaptureResult
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.hardware.display.DisplayManager
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Process
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Display
import android.view.Surface
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.roundToInt

class CameraService : Service() {
    companion object {
        private const val TAG = "Shuttercast"
        private const val CHANNEL_ID = "shuttercast"
        private const val NOTIFICATION_ID = 1

        @Volatile
        var instance: CameraService? = null
            private set
    }

    private data class Config(
        val width: Int,
        val height: Int,
        val fps: Int,
        val bitrateKbps: Int,
        val cameraId: String,
        val quality: String,
        val audioBitrateKbps: Int,
    )

    private data class StreamPlan(
        val size: Size,
        val fps: Int,
        val sensorFps: Int,
        val encoder: EncoderChoice,
        val highSpeed: Boolean,
        val frameStride: Int,
    )

    private val generation = AtomicLong()
    private val framesOut = AtomicLong()
    private val keyframesOut = AtomicLong()
    private lateinit var audioCapture: AudioCapture

    @Volatile private var thread: HandlerThread? = null
    @Volatile private var handler: Handler? = null
    @Volatile private var camera: CameraDevice? = null
    @Volatile private var session: CameraCaptureSession? = null
    @Volatile private var encoder: MediaCodec? = null
    @Volatile private var surface: Surface? = null
    @Volatile private var previewSurface: Surface? = null
    @Volatile private var previewTexture: SurfaceTexture? = null
    @Volatile private var highSpeed = false
    @Volatile private var frameStride = 1
    @Volatile private var requestBuilder: CaptureRequest.Builder? = null
    @Volatile private var characteristics: CameraCharacteristics? = null
    @Volatile private var sensorOrientation = 0
    @Volatile private var lensFacing = CameraCharacteristics.LENS_FACING_BACK
    @Volatile private var userRotation = 0
    @Volatile private var userMirror = false
    @Volatile private var torch = false
    @Volatile private var zoom = 1f
    @Volatile private var lastKeyframeRequestMs = 0L
    @Volatile private var qualityProfile = "fast"
    // Cached display rotation: querying DisplayManager.getDisplay() is a binder
    // IPC, so never do it per encoded frame (it was called inside rotationDegrees()).
    @Volatile private var displayRotation = Surface.ROTATION_0
    private var displayManager: DisplayManager? = null
    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) = Unit
        override fun onDisplayRemoved(displayId: Int) = Unit

        override fun onDisplayChanged(displayId: Int) {
            if (displayId == Display.DEFAULT_DISPLAY) {
                displayRotation = displayManager?.getDisplay(Display.DEFAULT_DISPLAY)?.rotation
                    ?: Surface.ROTATION_0
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        Log.i(TAG, "CameraService.onCreate")
        instance = this
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Streaming", NotificationManager.IMPORTANCE_LOW),
        )
        val dm = getSystemService(DisplayManager::class.java)
        displayManager = dm
        displayRotation = dm?.getDisplay(Display.DEFAULT_DISPLAY)?.rotation ?: Surface.ROTATION_0
        dm?.registerDisplayListener(displayListener, Handler(android.os.Looper.getMainLooper()))
        audioCapture = AudioCapture(applicationContext).also {
            it.setMuted(Commands.audioMuted)
            it.setGain(Commands.audioGain)
            it.setPreferredInput(Commands.audioInputId)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            report("camera_permission_denied", "The CAMERA permission is missing")
            stopSelf()
            return START_NOT_STICKY
        }
        var config = Config(
            intent?.getIntExtra("width", 1280) ?: 1280,
            intent?.getIntExtra("height", 720) ?: 720,
            intent?.getIntExtra("fps", 30) ?: 30,
            intent?.getIntExtra("bitrate", 4000) ?: 4000,
            intent?.getStringExtra("camera") ?: "0",
            intent?.getStringExtra("quality") ?: "fast",
            intent?.getIntExtra("audioBitrate", 0) ?: 0,
        )
        val micGranted = checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        val useAudio = config.audioBitrateKbps > 0 && micGranted
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Shuttercast")
            .setContentText("Streaming to your computer")
            .setSmallIcon(android.R.drawable.ic_menu_camera)
            .build()
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA or
                    if (useAudio) ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE else 0
                try {
                    startForeground(NOTIFICATION_ID, notification, types)
                } catch (error: SecurityException) {
                    if (!useAudio) throw error
                    // A microphone foreground service can be refused (e.g. started
                    // while the app is in the background). Keep video running.
                    report(
                        "audio_foreground_denied",
                        "Microphone foreground service was denied; streaming video without audio",
                        error,
                    )
                    startForeground(
                        NOTIFICATION_ID,
                        notification,
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA,
                    )
                    config = config.copy(audioBitrateKbps = 0)
                }
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (error: SecurityException) {
            report("foreground_start_failed", "Cannot run in the foreground", error)
            stopSelf()
            return START_NOT_STICKY
        }
        Log.i(TAG, "CameraService.onStartCommand: ${config.width}x${config.height}@${config.fps} ${config.bitrateKbps}kbps camera=${config.cameraId} quality=${config.quality} audio=${config.audioBitrateKbps}kbps micGranted=$micGranted")
        if (!start(config)) {
            stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun report(code: String, message: String, error: Throwable? = null) {
        Log.e(TAG, "$code: $message", error)
        val detail = error?.let { ": ${it.message ?: it.javaClass.simpleName}" }.orEmpty()
        Commands.reportError(code, "$message$detail")
    }

    override fun onDestroy() {
        displayManager?.unregisterDisplayListener(displayListener)
        stop()
        instance = null
        super.onDestroy()
    }

    @Synchronized
    private fun start(config: Config): Boolean {
        stop()
        framesOut.set(0)
        val manager = getSystemService(CameraManager::class.java)
        val id = if (manager.cameraIdList.contains(config.cameraId)) {
            config.cameraId
        } else {
            manager.cameraIdList.firstOrNull()
        }
        if (id == null) {
            report("no_camera", "No camera is available")
            return false
        }
        val properties = runCatching { manager.getCameraCharacteristics(id) }.getOrElse {
            report("camera_characteristics", "Cannot read camera $id", it)
            return false
        }
        // G35: clamp 1920x1080@60 to camera AND encoder capabilities.
        val chosen = runCatching { chooseStreamingConfig(properties, config) }.getOrElse {
            report("stream_config_unsupported", "No camera/encoder combination supports the requested stream", it)
            return false
        }
        val (size, fps, sensorFps, encoderChoice, useHighSpeed, stride) = chosen
        qualityProfile = config.quality.lowercase()
        val requestedKbps = config.bitrateKbps.coerceIn(500, 50000)
        val bitrateKbps = effectiveBitrate(requestedKbps, qualityProfile)
        highSpeed = useHighSpeed
        frameStride = stride
        Log.i(TAG, "CameraService.start: camera=$id chosen=${size.width}x${size.height}@$fps " +
            "sensor=${sensorFps}fps stride=$stride requested=${requestedKbps}kbps effective=${bitrateKbps}kbps " +
            "quality=$qualityProfile encoder=${encoderChoice.name} highSpeed=$useHighSpeed")
        val aeRanges = properties.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
        val minDurNs = runCatching {
            properties.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                ?.getOutputMinFrameDuration(SurfaceTexture::class.java, size)
        }.getOrNull()
        Log.i(TAG, "CameraService.diag: aeRanges=${aeRanges?.joinToString { "[${it.lower},${it.upper}]" }} " +
            "minDurNs=$minDurNs tsSource=${properties.get(CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE)} " +
            "aeLockAvailable=${properties.get(CameraCharacteristics.CONTROL_AE_LOCK_AVAILABLE)} " +
            "videoStab=${properties.get(CameraCharacteristics.CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES)?.contentToString()} " +
            "ois=${properties.get(CameraCharacteristics.LENS_INFO_AVAILABLE_OPTICAL_STABILIZATION)?.contentToString()} " +
            "frameRateRange=${if (useHighSpeed) Range(sensorFps, sensorFps) else frameRateRange(fps)}")
        val codec = runCatching { createEncoder(size, sensorFps, bitrateKbps, encoderChoice, qualityProfile) }.getOrElse {
            report("encoder_create_failed", "Cannot create the ${encoderChoice.name} encoder", it)
            return false
        }
        val inputSurface = runCatching { codec.createInputSurface() }.getOrElse {
            report("encoder_surface_failed", "Cannot create the encoder input surface", it)
            codec.release()
            return false
        }
        // Constrained high-speed sessions require a preview surface in addition
        // to the encoder input surface; keep a detached dummy SurfaceTexture.
        val preview = if (useHighSpeed) {
            val texture = SurfaceTexture(0).apply { setDefaultBufferSize(size.width, size.height) }
            previewTexture = texture
            Surface(texture).also { previewSurface = it }
        } else {
            null
        }
        val worker = HandlerThread("shuttercast-camera", Process.THREAD_PRIORITY_DISPLAY).apply {
            start()
        }
        val workerHandler = Handler(worker.looper)
        val mine = generation.get()
        characteristics = properties
        sensorOrientation = properties.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
        lensFacing = properties.get(CameraCharacteristics.LENS_FACING)
            ?: CameraCharacteristics.LENS_FACING_BACK
        thread = worker
        handler = workerHandler
        encoder = codec
        surface = inputSurface
        var lastOutputNs = System.nanoTime()
        var lastPtsUs = 0L
        codec.setCallback(object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(codec: MediaCodec, index: Int) = Unit

            override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                val buffer = codec.getOutputBuffer(index)
                try {
                    if (generation.get() != mine || buffer == null) {
                        return
                    }
                    if (info.size <= 0 || info.offset < 0 || info.offset + info.size > buffer.capacity()) {
                        return
                    }
                    buffer.position(info.offset)
                    val count = framesOut.incrementAndGet()
                    val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                    val keyCount = if (isKey) keyframesOut.incrementAndGet() else keyframesOut.get()
                    val nowNs = System.nanoTime()
                    val dtUs = (nowNs - lastOutputNs) / 1000
                    val ptsDtUs = info.presentationTimeUs - lastPtsUs
                    lastOutputNs = nowNs
                    lastPtsUs = info.presentationTimeUs
                    if (count <= 12 || count % 30L == 0L || count % 100L == 0L || (isKey && keyCount <= 3)) {
                        Log.i(TAG, "CameraService.onOutputBufferAvailable: frame=$count keyframe=$keyCount size=${info.size} key=$isKey " +
                            "config=${(info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0} " +
                            "dtUs=$dtUs ptsDtUs=$ptsDtUs ptsUs=${info.presentationTimeUs}")
                    }
                    val isCodecConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                    // Never stride-drop keyframes or codec config: the decoder
                    // needs at least one clean IDR + SPS/PPS to recover.
                    if (frameStride > 1 && !isCodecConfig && !isKey &&
                        count % frameStride.toLong() != 0L
                    ) {
                        return
                    }
                    if (isCodecConfig) {
                        val data = ByteArray(info.size)
                        buffer.get(data)
                        Log.i(TAG, "CameraService: codec config buffer size=${data.size}")
                        Native.setCodecConfig(data)
                    } else {
                        Native.pushVideo(
                            buffer,
                            info.size,
                            info.presentationTimeUs,
                            isKey,
                            rotationDegrees(),
                            userMirror,
                        )
                    }
                } catch (error: Exception) {
                    report("frame_handoff_failed", "Cannot hand a frame to the sender", error)
                } finally {
                    codec.releaseOutputBuffer(index, false)
                }
            }

            override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
                if (generation.get() != mine) {
                    return
                }
                val config = format.getByteBuffer("csd-0") ?: run {
                    Log.w(TAG, "CameraService.onOutputFormatChanged: no csd-0")
                    return
                }
                val data = ByteArray(config.remaining())
                config.get(data)
                Log.i(TAG, "CameraService.onOutputFormatChanged: csd-0 size=${data.size}")
                Native.setCodecConfig(data)
            }

            override fun onError(codec: MediaCodec, error: MediaCodec.CodecException) {
                report("encoder_error", "The H.264 encoder failed", error)
                fail(mine)
            }
        }, workerHandler)
        codec.start()
        Log.i(TAG, "CameraService.diag: inputFormat=${codec.inputFormat}" +
            " outputFormat=${codec.outputFormat}")
        if (config.audioBitrateKbps > 0) {
            audioCapture.setMuted(Commands.audioMuted)
            audioCapture.setGain(Commands.audioGain)
            audioCapture.setPreferredInput(Commands.audioInputId)
            audioCapture.start(config.audioBitrateKbps)
        }
        workerHandler.post {
            if (generation.get() != mine) {
                return@post
            }
            try {
                manager.openCamera(id, object : CameraDevice.StateCallback() {
                    override fun onOpened(device: CameraDevice) {
                        if (generation.get() != mine) {
                            device.close()
                            return
                        }
                        camera = device
                        openSession(device, inputSurface, preview, sensorFps, useHighSpeed, workerHandler, mine)
                    }

                    override fun onDisconnected(device: CameraDevice) {
                        device.close()
                        fail(mine, "camera_disconnected", "The camera was disconnected")
                    }

                    override fun onError(device: CameraDevice, error: Int) {
                        device.close()
                        fail(mine, "camera_error", "Camera device error $error")
                    }
                }, workerHandler)
            } catch (error: SecurityException) {
                report("camera_permission_denied", "The camera permission is missing", error)
                fail(mine)
            }
        }
        return true
    }

    private fun fail(mine: Long, code: String? = null, message: String? = null) {
        if (generation.get() != mine) {
            return
        }
        if (code != null && message != null) {
            report(code, message)
        }
        stop()
        stopSelf()
    }

    private fun openSession(
        device: CameraDevice,
        surface: Surface,
        preview: Surface?,
        fps: Int,
        useHighSpeed: Boolean,
        handler: Handler,
        mine: Long,
    ) {
        val callback = object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(captureSession: CameraCaptureSession) {
                if (generation.get() != mine) {
                    captureSession.close()
                    return
                }
                session = captureSession
                val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
                Log.i(TAG, "CameraService.diag: TEMPLATE_RECORD aeRange=" +
                    builder.get(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE) +
                    " afMode=" + builder.get(CaptureRequest.CONTROL_AF_MODE) +
                    " aeMode=" + builder.get(CaptureRequest.CONTROL_AE_MODE) +
                    " videoStab=" + builder.get(CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE) +
                    " ois=" + builder.get(CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE))
                builder.addTarget(surface)
                if (preview != null) builder.addTarget(preview)
                // G35: only set AF modes the camera actually advertises.
                val afModes = characteristics
                    ?.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES)
                    ?: IntArray(0)
                when {
                    CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO in afModes ->
                        builder.set(
                            CaptureRequest.CONTROL_AF_MODE,
                            CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO,
                        )
                    CaptureRequest.CONTROL_AF_MODE_AUTO in afModes ->
                        builder.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_AUTO)
                }
                val targetRange = if (useHighSpeed) Range(fps, fps) else frameRateRange(fps)
                builder.set(CaptureRequest.CONTROL_AE_LOCK, false)
                val stabModes = characteristics
                    ?.get(CameraCharacteristics.CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES)
                    ?: IntArray(0)
                if (CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF in stabModes) {
                    builder.set(
                        CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                        CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF,
                    )
                }
                val oisModes = characteristics
                    ?.get(CameraCharacteristics.LENS_INFO_AVAILABLE_OPTICAL_STABILIZATION)
                    ?: IntArray(0)
                if (CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE_OFF in oisModes) {
                    builder.set(
                        CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE,
                        CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE_OFF,
                    )
                }
                builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, targetRange)
                Log.i(TAG, "CameraService.diag: requestedAeRange=$targetRange highSpeed=$useHighSpeed")
                requestBuilder = builder
                applyControls(builder)
                var resultCount = 0
                val captureCallback = object : CameraCaptureSession.CaptureCallback() {
                    override fun onCaptureCompleted(
                        session: CameraCaptureSession,
                        request: CaptureRequest,
                        result: TotalCaptureResult,
                    ) {
                        resultCount++
                        if (resultCount <= 5 || resultCount % 30 == 0) {
                            Log.i(TAG, "CameraService.diag: captureResult=$resultCount " +
                                "aeRange=${result.get(CaptureResult.CONTROL_AE_TARGET_FPS_RANGE)} " +
                                "exposureNs=${result.get(CaptureResult.SENSOR_EXPOSURE_TIME)} " +
                                "frameDurationNs=${result.get(CaptureResult.SENSOR_FRAME_DURATION)} " +
                                "iso=${result.get(CaptureResult.SENSOR_SENSITIVITY)} " +
                                "sensorTs=${result.get(CaptureResult.SENSOR_TIMESTAMP)}")
                        }
                    }
                }
                try {
                    if (useHighSpeed && captureSession is CameraConstrainedHighSpeedCaptureSession) {
                        val requests = captureSession.createHighSpeedRequestList(builder.build())
                        Log.i(TAG, "CameraService.openSession: highSpeed burst size=${requests.size}")
                        captureSession.setRepeatingBurst(requests, captureCallback, handler)
                    } else {
                        captureSession.setRepeatingRequest(builder.build(), captureCallback, handler)
                    }
                    Log.i(TAG, "CameraService.openSession: repeating capture started")
                } catch (error: Exception) {
                    report("capture_start_failed", "Cannot start the capture", error)
                    fail(mine)
                }
            }

            override fun onConfigureFailed(captureSession: CameraCaptureSession) {
                report("session_config_failed", "The capture session could not be configured")
                captureSession.close()
                fail(mine)
            }
        }
        if (useHighSpeed) {
            device.createConstrainedHighSpeedCaptureSession(
                listOfNotNull(preview, surface), callback, handler,
            )
        } else {
            val executor = Executor { task -> handler.post(task) }
            device.createCaptureSession(
                SessionConfiguration(
                    SessionConfiguration.SESSION_REGULAR,
                    listOf(OutputConfiguration(surface)),
                    executor,
                    callback,
                ),
            )
        }
    }

    private fun applyControls(builder: CaptureRequest.Builder) {
        builder.set(
            CaptureRequest.FLASH_MODE,
            if (torch) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
        )
        val properties = characteristics ?: return
        if (zoom <= 1f) {
            return
        }
        val active = properties.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE) ?: return
        val maxZoom = properties.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM) ?: 1f
        val factor = zoom.coerceIn(1f, maxZoom)
        val width = (active.width() / factor).roundToInt()
        val height = (active.height() / factor).roundToInt()
        val left = (active.width() - width) / 2
        val top = (active.height() - height) / 2
        builder.set(CaptureRequest.SCALER_CROP_REGION, Rect(left, top, left + width, top + height))
    }

    private fun frameRateRange(fps: Int): Range<Int> {
        val ranges = characteristics
            ?.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: return Range(fps, fps)
        // Prefer a fixed [fps, fps] range. A range with a low lower bound (on the
        // iQOO I2127 camera 0: [14, 30]) allows AE to lengthen exposure up to
        // 60 ms in dim light, silently halving the capture rate to ~16.7 fps.
        ranges.firstOrNull { it.lower == fps && it.upper == fps }?.let { return it }
        return ranges.filter { it.lower <= fps && it.upper >= fps }
            .maxByOrNull { it.lower }
            ?: ranges.maxByOrNull { it.upper }
            ?: Range(fps, fps)
    }

    private data class EncoderChoice(
        val name: String,
        val vbr: Boolean,
        val cbr: Boolean,
        val cq: Boolean,
    )

    private data class RankedEncoder(
        val choice: EncoderChoice,
        val hardware: Boolean,
        val qcom: Boolean,
        val vbr: Boolean,
    )

    /** G35: clamp the requested 1920x1080@60 to camera and encoder caps. */
    private fun chooseStreamingConfig(
        properties: CameraCharacteristics,
        request: Config,
    ): StreamPlan {
        val map = properties.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        // HFR (>30 fps) uses the constrained high-speed capture session. The
        // camera only exposes fixed high-speed rates (e.g. 120/240 on 720p),
        // and decimating encoded frames would break H.264 reference chains, so
        // every encoded frame is forwarded. The desktop decodes all of them and
        // renders at the requested fps (120 Hz sensor -> 60 fps playout).
        val hsSize = Size(request.width, request.height)
        // Guarded because getHighSpeedVideoFpsRangesFor throws
        // IllegalArgumentException for non-HFR sizes such as 1920x1080.
        val hsRanges = runCatching { map?.getHighSpeedVideoFpsRangesFor(hsSize) }
            .getOrNull() ?: emptyArray()
        val sensorFps = if (request.fps > 30) {
            hsRanges.filter { it.lower == it.upper && it.upper > 30 }
                .map { it.upper }
                .distinct()
                .sorted()
                .firstOrNull { it >= request.fps && it % request.fps == 0 }
        } else {
            null
        }
        if (sensorFps != null) {
            val choice = runCatching { selectEncoder(hsSize, sensorFps) }.getOrNull()
            if (choice != null) {
                Log.i(TAG, "CameraService.chooseStreamingConfig: HFR ${hsSize.width}x${hsSize.height}@${request.fps} " +
                    "sensor=$sensorFps stride=1 ranges=" +
                    hsRanges.joinToString { "[${it.lower},${it.upper}]" })
                return StreamPlan(hsSize, request.fps, sensorFps, choice, true, 1)
            }
        }
        val cameraSizes = map?.getOutputSizes(SurfaceTexture::class.java)
            ?: arrayOf(Size(request.width, request.height))
        val byArea = compareByDescending<Size> { it.width.toLong() * it.height }
        val sizes = cameraSizes.filter { it.width <= request.width && it.height <= request.height }
            .sortedWith(byArea)
            .ifEmpty { cameraSizes.sortedWith(byArea) }
        val ranges = properties.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: arrayOf(Range(request.fps, request.fps))
        val rates = ranges.filter { it.lower <= request.fps && it.upper >= request.fps }
            .ifEmpty { ranges.filter { it.upper <= request.fps } }
            .ifEmpty { ranges.toList() }
            .map { minOf(request.fps, it.upper).coerceAtLeast(it.lower) }
            .distinct()
            .sortedDescending()
        var lastError: Throwable? = null
        for (size in sizes) {
            val minFrameDurationNs = runCatching {
                map?.getOutputMinFrameDuration(SurfaceTexture::class.java, size) ?: 0L
            }.getOrDefault(0L)
            val maxCameraFps = if (minFrameDurationNs > 0) {
                1_000_000_000.0 / minFrameDurationNs
            } else {
                Double.MAX_VALUE
            }
            for (fps in rates) {
                if (fps.toDouble() > maxCameraFps + 0.001) continue
                val choice = runCatching { selectEncoder(size, fps) }
                    .onFailure { lastError = it }
                    .getOrNull() ?: continue
                return StreamPlan(size, fps, fps, choice, false, 1)
            }
        }
        throw IllegalStateException(
            "No H.264 encoder supports ${request.width}x${request.height}@${request.fps}",
            lastError,
        )
    }

    /** G35: validate surface color format, VBR->CBR fallback, size/rate and hardware acceleration. */
    private fun selectEncoder(size: Size, fps: Int): EncoderChoice {
        val encoders = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter {
            it.isEncoder && it.supportedTypes.any { type ->
                type.equals(MediaFormat.MIMETYPE_VIDEO_AVC, ignoreCase = true)
            }
        }
        val ranked = encoders.mapNotNull { info ->
            val caps = runCatching { info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC) }
                .getOrNull() ?: return@mapNotNull null
            val colorFormats = caps.colorFormats ?: IntArray(0)
            if (MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface !in colorFormats) {
                return@mapNotNull null
            }
            val encoderCaps = caps.encoderCapabilities ?: return@mapNotNull null
            val vbr = encoderCaps.isBitrateModeSupported(
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR,
            )
            val cbr = encoderCaps.isBitrateModeSupported(
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
            )
            val cq = encoderCaps.isBitrateModeSupported(
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CQ,
            )
            if (!vbr && !cbr && !cq) return@mapNotNull null
            val videoCaps = caps.videoCapabilities ?: return@mapNotNull null
            if (!videoCaps.areSizeAndRateSupported(size.width, size.height, fps.toDouble())) {
                return@mapNotNull null
            }
            val software = info.name.startsWith("OMX.google") || info.name.startsWith("c2.android")
            // FEATURE_Hardware is not in the public SDK stubs; use the official
            // isHardwareAccelerated() on API 29+ with a name-based fallback.
            val hardware = !software && if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                info.isHardwareAccelerated
            } else {
                true
            }
            val qcom = hardware &&
                (info.name.startsWith("c2.qcom") || info.name.startsWith("OMX.qcom"))
            RankedEncoder(EncoderChoice(info.name, vbr, cbr, cq), hardware, qcom, vbr)
        }
        return ranked.sortedWith(
            compareByDescending<RankedEncoder> { it.hardware }
                .thenByDescending { it.qcom }
                .thenByDescending { it.vbr }
                .thenBy { it.choice.name },
        ).firstOrNull()?.choice
            ?: throw IllegalStateException(
                "No H.264 surface encoder supports ${size.width}x${size.height}@$fps",
            )
    }

    private fun effectiveBitrate(requestedKbps: Int, quality: String): Int {
        val scaled = when (quality.lowercase()) {
            "ultrafast" -> requestedKbps * 3 / 2
            "superfast" -> requestedKbps * 5 / 4
            "slow" -> requestedKbps * 6 / 5
            "graphic" -> requestedKbps * 2
            else -> requestedKbps
        }
        return scaled.coerceIn(500, 50000)
    }

    private fun bitrateModeFor(choice: EncoderChoice, quality: String): Int {
        val q = quality.lowercase()
        return when (q) {
            "graphic" -> when {
                choice.cq -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CQ
                choice.cbr -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                else -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
            }
            "medium", "slow" -> when {
                choice.cbr -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                choice.vbr -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
                else -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CQ
            }
            else -> when {
                choice.vbr -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
                choice.cbr -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                else -> MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CQ
            }
        }
    }

    private fun createEncoder(
        size: Size,
        fps: Int,
        bitrateKbps: Int,
        choice: EncoderChoice,
        quality: String,
    ): MediaCodec {
        val format = MediaFormat.createVideoFormat(
            MediaFormat.MIMETYPE_VIDEO_AVC,
            size.width,
            size.height,
        )
        val mode = bitrateModeFor(choice, quality)
        format.setInteger(
            MediaFormat.KEY_COLOR_FORMAT,
            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
        )
        format.setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps * 1000)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, fps)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            format.setInteger(MediaFormat.KEY_CAPTURE_RATE, fps)
        }
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
        format.setInteger(MediaFormat.KEY_BITRATE_MODE, mode)
        format.setInteger(MediaFormat.KEY_LATENCY, 1)
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        val codec = MediaCodec.createByCodecName(choice.name)
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        Log.i(TAG, "CameraService.createEncoder: mode=$mode bitrate=${bitrateKbps}kbps quality=$quality")
        return codec
    }

    private fun rotationDegrees(): Int {
        val device = when (displayRotation) {
            Surface.ROTATION_90 -> 90
            Surface.ROTATION_180 -> 180
            Surface.ROTATION_270 -> 270
            else -> 0
        }
        val base = if (lensFacing == CameraCharacteristics.LENS_FACING_FRONT) {
            (sensorOrientation + device) % 360
        } else {
            (sensorOrientation - device + 360) % 360
        }
        return (base + userRotation) % 360
    }

    @Synchronized
    fun stopStream() {
        Log.i(TAG, "CameraService.stopStream")
        stop()
        framesOut.set(0)
        keyframesOut.set(0)
        lastKeyframeRequestMs = 0L
    }

    @Synchronized
    private fun stop() {
        generation.incrementAndGet()
        if (::audioCapture.isInitialized) {
            audioCapture.stop()
        }
        val workerHandler = handler
        val worker = thread
        val closingSession = session
        val closingCamera = camera
        val closingEncoder = encoder
        val closingSurface = surface
        val closingPreview = previewSurface
        val closingTexture = previewTexture
        val release = Runnable {
            runCatching { closingSession?.stopRepeating() }
            runCatching { closingSession?.close() }
            runCatching { closingCamera?.close() }
            runCatching { closingEncoder?.stop() }
            runCatching { closingEncoder?.release() }
            runCatching { closingSurface?.release() }
            runCatching { closingPreview?.release() }
            runCatching { closingTexture?.release() }
            // Quit only after CameraDevice.close() has posted its callbacks,
            // otherwise the looper is already quitting while close() runs.
            worker?.quitSafely()
        }
        if (workerHandler != null) {
            workerHandler.post(release)
        } else {
            release.run()
        }
        session = null
        camera = null
        encoder = null
        surface = null
        previewSurface = null
        previewTexture = null
        highSpeed = false
        frameStride = 1
        requestBuilder = null
        characteristics = null
        thread = null
        handler = null
    }

    private fun updateRequest() {
        val workerHandler = handler ?: return
        val mine = generation.get()
        workerHandler.post {
            if (generation.get() != mine) {
                return@post
            }
            val builder = requestBuilder ?: return@post
            applyControls(builder)
            try {
                val current = session ?: return@post
                if (highSpeed && current is CameraConstrainedHighSpeedCaptureSession) {
                    current.setRepeatingBurst(current.createHighSpeedRequestList(builder.build()), null, workerHandler)
                } else {
                    current.setRepeatingRequest(builder.build(), null, workerHandler)
                }
            } catch (error: Exception) {
                report("capture_update_failed", "Cannot update the capture request", error)
            }
        }
    }

    fun requestKeyFrame() {
        val encoder = encoder ?: run {
            Log.w(TAG, "CameraService.requestKeyFrame: no encoder")
            return
        }
        val now = System.currentTimeMillis()
        if (now - lastKeyframeRequestMs < 400L) return
        lastKeyframeRequestMs = now
        Log.i(TAG, "CameraService.requestKeyFrame")
        runCatching {
            encoder.setParameters(Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            })
        }.onFailure { Log.w(TAG, "CameraService.requestKeyFrame failed", it) }
    }

    fun setBitrate(kbps: Int) {
        val encoder = encoder ?: return
        val clamped = effectiveBitrate(kbps.coerceIn(500, 50000), qualityProfile)
        Log.i(TAG, "CameraService.setBitrate: requested=$kbps clamped=$clamped quality=$qualityProfile")
        runCatching {
            encoder.setParameters(Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, clamped * 1000)
            })
        }
    }

    fun setTorch(on: Boolean) {
        torch = on
        updateRequest()
    }

    fun setZoom(factor: Float) {
        zoom = factor.coerceAtLeast(1f)
        updateRequest()
    }

    fun setMirror(on: Boolean) {
        userMirror = on
    }

    fun setRotation(degrees: Int) {
        userRotation = ((degrees % 360) + 360) % 360
    }

    fun setAudioMute(muted: Boolean) {
        if (::audioCapture.isInitialized) {
            audioCapture.setMuted(muted)
        }
    }

    fun setAudioGain(gain: Float) {
        if (::audioCapture.isInitialized) {
            audioCapture.setGain(gain)
        }
    }

    fun setAudioInput(inputId: String) {
        if (::audioCapture.isInitialized) {
            audioCapture.setPreferredInput(inputId)
        }
    }
}
