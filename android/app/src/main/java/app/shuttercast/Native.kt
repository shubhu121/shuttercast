package app.shuttercast

import java.nio.ByteBuffer

object Native {
    init {
        System.loadLibrary("shuttercast_android")
    }

    external fun start(
        address: String,
        deviceName: String,
        model: String,
        os: String,
        filesDir: String,
    )

    external fun setAddress(address: String)

    external fun setCameraInfo(cameras: Array<String>)

    external fun setCodecConfig(data: ByteArray)

    external fun pushVideo(
        buffer: ByteBuffer,
        size: Int,
        timestampUs: Long,
        keyframe: Boolean,
        rotation: Int,
        mirror: Boolean,
    )

    external fun reportError(code: String, message: String)

    external fun reportPermissionResult(requestCode: Int, granted: Boolean)
}
