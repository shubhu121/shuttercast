package app.shuttercast

import android.Manifest
import android.app.ForegroundServiceStartNotAllowedException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log

object Commands {
    private const val TAG = "Shuttercast"

    @Volatile
    var context: Context? = null

    // Staged audio controls: Native callbacks can arrive just before the
    // foreground service has created CameraService/AudioCapture.
    @Volatile
    var audioMuted: Boolean = false
        private set

    @Volatile
    var audioGain: Float = 1.0f
        private set

    @Volatile
    var audioInputId: String = ""
        private set

    @JvmStatic
    fun reportError(code: String, message: String) {
        Log.e(TAG, "$code: $message")
        Native.reportError(code, message)
    }

    @JvmStatic
    fun startCamera(
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        cameraId: String,
        quality: String,
        audioBitrateKbps: Int,
    ) {
        Log.i(TAG, "Commands.startCamera entry: ${width}x${height}@$fps ${bitrateKbps}kbps camera=$cameraId quality=$quality audio=${audioBitrateKbps}kbps")
        val context = context ?: run {
            reportError("no_context", "Cannot start the camera service without an application context")
            return
        }
        val permission = checkCameraPermission(context)
        Log.i(TAG, "Commands.startCamera CAMERA permission=$permission")
        if (permission != PackageManager.PERMISSION_GRANTED) {
            reportError("camera_permission_denied", "CAMERA permission is not granted")
            return
        }
        val intent = Intent(context, CameraService::class.java).apply {
            putExtra("width", width)
            putExtra("height", height)
            putExtra("fps", fps)
            putExtra("bitrate", bitrateKbps)
            putExtra("camera", cameraId)
            putExtra("quality", quality)
            putExtra("audioBitrate", audioBitrateKbps)
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                try {
                    context.startForegroundService(intent)
                    Log.i(TAG, "Commands.startCamera startForegroundService OK")
                } catch (error: ForegroundServiceStartNotAllowedException) {
                    reportError("fgs_start_not_allowed", error.message ?: "Foreground start blocked by Android")
                    return
                }
            } else {
                context.startForegroundService(intent)
                Log.i(TAG, "Commands.startCamera startForegroundService OK")
            }
        } catch (error: SecurityException) {
            reportError("fgs_security", error.message ?: "Foreground camera service start denied")
        } catch (error: IllegalStateException) {
            reportError("fgs_start_failed", error.message ?: "Cannot start foreground camera service")
        }
    }

    private fun checkCameraPermission(context: Context): Int =
        context.checkSelfPermission(Manifest.permission.CAMERA)

    @JvmStatic
    fun stopCamera() {
        val service = CameraService.instance
        if (service != null) {
            // Keep the foreground service alive between streams: Android 14
            // blocks startForegroundService() from a background app after a
            // previous FGS has stopped (mAllowStartForeground false).
            service.stopStream()
        } else {
            context?.stopService(Intent(context, CameraService::class.java))
        }
    }

    @JvmStatic
    fun shutdownCameraService() {
        context?.stopService(Intent(context, CameraService::class.java))
    }

    @JvmStatic
    fun requestKeyFrame() {
        CameraService.instance?.requestKeyFrame()
    }

    @JvmStatic
    fun setBitrate(kbps: Int) {
        CameraService.instance?.setBitrate(kbps)
    }

    @JvmStatic
    fun setTorch(on: Boolean) {
        CameraService.instance?.setTorch(on)
    }

    @JvmStatic
    fun setZoom(factor: Float) {
        CameraService.instance?.setZoom(factor)
    }

    @JvmStatic
    fun setMirror(on: Boolean) {
        CameraService.instance?.setMirror(on)
    }

    @JvmStatic
    fun setRotation(degrees: Int) {
        CameraService.instance?.setRotation(degrees)
    }

    @JvmStatic
    fun setAudioMute(muted: Boolean) {
        audioMuted = muted
        CameraService.instance?.setAudioMute(muted)
    }

    @JvmStatic
    fun setAudioGain(gain: Float) {
        if (gain.isFinite() && gain >= 0f) {
            audioGain = gain
            CameraService.instance?.setAudioGain(gain)
        } else {
            Log.w(TAG, "Ignoring invalid audio gain $gain")
        }
    }

    @JvmStatic
    fun setAudioInput(inputId: String) {
        audioInputId = inputId
        CameraService.instance?.setAudioInput(inputId)
    }
}
