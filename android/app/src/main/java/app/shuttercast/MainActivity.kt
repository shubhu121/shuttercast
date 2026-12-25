package app.shuttercast

import android.Manifest
import android.app.NativeActivity
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.util.Log
import java.net.Inet4Address
import java.net.NetworkInterface

class MainActivity : NativeActivity() {
    private var multicastLock: WifiManager.MulticastLock? = null
    private var networkCallbacks: List<ConnectivityManager.NetworkCallback> = emptyList()

    @Volatile
    private var advertisedAddress: String? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i("Shuttercast", "MainActivity.onCreate entry")
        Commands.context = applicationContext
        requestPermissions(
            arrayOf(Manifest.permission.CAMERA, Manifest.permission.POST_NOTIFICATIONS),
            PERMISSION_REQUEST,
        )
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        multicastLock = wifi.createMulticastLock("shuttercast-mdns").apply {
            setReferenceCounted(false)
            acquire()
        }
        // G08: publish the camera list before Native.start so the first Hello
        // advertises all device cameras (iQOO IDs 0, 1, 3).
        Log.i("Shuttercast", "MainActivity.onCreate calling Native.setCameraInfo/start")
        Native.setCameraInfo(cameraInfo())
        val address = localAddress()
        advertisedAddress = address.ifEmpty { null }
        Native.start(
            address,
            Build.MODEL,
            Build.MODEL,
            "Android " + Build.VERSION.RELEASE,
            filesDir.absolutePath,
        )
        registerNetworkCallbacks()
    }

    /** Re-advertise the LAN IP whenever Wi-Fi or another network changes. */
    private fun registerNetworkCallbacks() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) return
        val manager = getSystemService(ConnectivityManager::class.java) ?: return
        // Separate instances: ConnectivityManager keys registrations by the
        // callback object, so reusing one for both requests can leak one on
        // unregister.
        val registered = mutableListOf<ConnectivityManager.NetworkCallback>()
        runCatching {
            val callback = addressCallback()
            manager.registerDefaultNetworkCallback(callback)
            callback
        }.onSuccess { registered += it }
            .onFailure { Log.w("Shuttercast", "cannot observe the default network", it) }
        // Also watch non-default networks (e.g. Wi-Fi without internet).
        // An empty NetworkRequest matches every network.
        runCatching {
            val callback = addressCallback()
            manager.registerNetworkCallback(NetworkRequest.Builder().build(), callback)
            callback
        }.onSuccess { registered += it }
            .onFailure { Log.w("Shuttercast", "cannot observe all networks", it) }
        networkCallbacks = registered
    }

    private fun addressCallback() = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = refreshAdvertisedAddress()

        override fun onLinkPropertiesChanged(
            network: Network,
            linkProperties: LinkProperties,
        ) = refreshAdvertisedAddress()

        override fun onLost(network: Network) = refreshAdvertisedAddress()
    }

    private fun refreshAdvertisedAddress() {
        val address = localAddress()
        if (address.isEmpty()) return
        if (advertisedAddress == address) return
        advertisedAddress = address
        Log.i("Shuttercast", "advertised IP changed to $address")
        Native.setAddress(address)
    }

    override fun onResume() {
        super.onResume()
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            Native.setCameraInfo(cameraInfo())
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != PERMISSION_REQUEST) return
        val cameraGranted = permissions.zip(grantResults.toTypedArray()).any { (permission, result) ->
            permission == Manifest.permission.CAMERA && result == PackageManager.PERMISSION_GRANTED
        }
        Native.reportPermissionResult(requestCode, cameraGranted)
        if (cameraGranted) {
            Native.setCameraInfo(cameraInfo())
        }
    }

    override fun onDestroy() {
        val manager = getSystemService(ConnectivityManager::class.java)
        networkCallbacks.forEach { callback ->
            runCatching { manager?.unregisterNetworkCallback(callback) }
                .onFailure { Log.w("Shuttercast", "cannot unregister a network callback", it) }
        }
        networkCallbacks = emptyList()
        Commands.shutdownCameraService()
        multicastLock?.release()
        multicastLock = null
        super.onDestroy()
    }

    private fun localAddress(): String {
        // Prefer a real LAN interface (wlan*/eth*) over cellular (rmnet/ccmni/
        // pdp). ConnectivityManager.activeNetwork is often mobile data when
        // Wi-Fi has no internet, and allNetworks can omit a non-default Wi-Fi
        // interface; enumerating NetworkInterface sees the actual wlan2 IPv4.
        data class Candidate(
            val name: String,
            val address: String,
            val up: Boolean,
            val loopback: Boolean,
        )
        val candidates = runCatching { NetworkInterface.getNetworkInterfaces()?.toList().orEmpty() }
            .getOrDefault(emptyList())
            .flatMap { iface ->
                val addresses = runCatching { iface.inetAddresses?.toList().orEmpty() }
                    .getOrDefault(emptyList())
                    .filterIsInstance<Inet4Address>()
                    .filter { !it.isLoopbackAddress }
                addresses.map { address ->
                    Candidate(
                        name = iface.name.orEmpty(),
                        address = address.hostAddress.orEmpty(),
                        up = iface.isUp,
                        loopback = iface.isLoopback,
                    )
                }
            }
            .filter { it.up && !it.loopback && it.address.isNotEmpty() }
        candidates.firstOrNull {
            it.name.startsWith("wlan") || it.name.startsWith("eth") || it.name.startsWith("ap")
        }?.let { return it.address }
        candidates.firstOrNull {
            !it.name.startsWith("rmnet") &&
                !it.name.startsWith("ccmni") &&
                !it.name.startsWith("pdp") &&
                !it.name.startsWith("tun") &&
                !it.name.startsWith("dummy")
        }?.let { return it.address }
        candidates.firstOrNull()?.let { return it.address }
        val manager = getSystemService(ConnectivityManager::class.java) ?: return ""
        val active = manager.activeNetwork ?: return ""
        val properties = manager.getLinkProperties(active) ?: return ""
        return properties.linkAddresses
            .map { it.address }
            .firstOrNull { it is Inet4Address && !it.isLoopbackAddress }
            ?.hostAddress
            ?: ""
    }

    private data class EncoderLimit(
        val caps: MediaCodecInfo.VideoCapabilities,
        val maxKbps: Int,
    )

    private data class FeasibleTarget(
        val width: Int,
        val height: Int,
        val fps: Int,
        val sensorFps: Int,
        val maxKbps: Int,
    )

    private fun h264EncoderLimits(): List<EncoderLimit> {
        val infos = runCatching {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
                info.isEncoder && info.supportedTypes.any {
                    it.equals(MediaFormat.MIMETYPE_VIDEO_AVC, ignoreCase = true)
                }
            }
        }.getOrNull() ?: emptyList()
        val hardware = infos.filter {
            Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || it.isHardwareAccelerated
        }
        val chosen = hardware.ifEmpty { infos }
        return chosen.mapNotNull { info ->
            val caps = runCatching { info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC) }
                .getOrNull() ?: return@mapNotNull null
            val video = caps.videoCapabilities ?: return@mapNotNull null
            val maxKbps = runCatching {
                (video.bitrateRange.upper / 1000).coerceIn(1000, 100_000)
            }.getOrDefault(50_000)
            EncoderLimit(video, maxKbps)
        }
    }

    private fun supports(
        encoders: List<EncoderLimit>,
        width: Int,
        height: Int,
        fps: Int,
    ): Boolean = encoders.any { encoder ->
        runCatching {
            encoder.caps.areSizeAndRateSupported(width, height, fps.toDouble())
        }.getOrDefault(false)
    }

    private fun maxBitrate(encoders: List<EncoderLimit>, width: Int, height: Int, fps: Int): Int {
        val matching = encoders.filter { encoder ->
            runCatching {
                encoder.caps.areSizeAndRateSupported(width, height, fps.toDouble())
            }.getOrDefault(false)
        }
        return matching.maxOfOrNull { it.maxKbps } ?: 12_000
    }

    /**
     * Enumerates every device-feasible (width, height, fps) target from
     * Camera2 stream config + AE ranges + fixed HFR rates, filtered by hardware
     * H.264 encoder capability. Nothing is hardcoded: 120/240 Hz HFR rates are
     * included when the camera advertises them, plus a 60 fps playout target
     * derived from a divisible sensor rate (e.g. 120 Hz -> 60 fps).
     */
    private fun feasibleTargets(
        characteristics: CameraCharacteristics,
        encoders: List<EncoderLimit>,
    ): List<FeasibleTarget> {
        if (encoders.isEmpty()) return emptyList()
        val map = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?: return emptyList()
        val found = LinkedHashSet<FeasibleTarget>()
        val aeRanges = characteristics
            .get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: emptyArray()
        val sizes = runCatching { map.getOutputSizes(SurfaceTexture::class.java) }
            .getOrNull() ?: emptyArray()
        for (size in sizes) {
            val minDurationNs = runCatching {
                map.getOutputMinFrameDuration(SurfaceTexture::class.java, size)
            }.getOrNull() ?: 0L
            val maxByDuration = if (minDurationNs > 0) {
                (1_000_000_000L / minDurationNs).toInt()
            } else {
                60
            }
            val maxNormal = minOf(60, maxByDuration)
            val fpsChoices = aeRanges
                .map { it.upper }
                .filter { it in 15..maxNormal }
                .distinct()
                .sorted()
                .ifEmpty { listOf(minOf(30, maxNormal)).filter { it >= 15 } }
            for (fps in fpsChoices) {
                if (!supports(encoders, size.width, size.height, fps)) continue
                found += FeasibleTarget(
                    size.width,
                    size.height,
                    fps,
                    fps,
                    maxBitrate(encoders, size.width, size.height, fps),
                )
            }
        }
        val highSpeedSizes = runCatching { map.getHighSpeedVideoSizes() }
            .getOrNull() ?: emptyArray()
        for (size in highSpeedSizes) {
            val ranges = runCatching { map.getHighSpeedVideoFpsRangesFor(size) }
                .getOrNull() ?: continue
            val fixedRates = ranges
                .filter { it.lower == it.upper && it.upper > 30 }
                .map { it.upper }
                .distinct()
                .sorted()
            for (rate in fixedRates) {
                if (!supports(encoders, size.width, size.height, rate)) continue
                found += FeasibleTarget(
                    size.width,
                    size.height,
                    rate,
                    rate,
                    maxBitrate(encoders, size.width, size.height, rate),
                )
            }
            // Stream a divisible HFR sensor rate (120/240...) and let the
            // desktop decode all frames, playing out at 60 fps.
            val divisible = fixedRates.firstOrNull { it >= 60 && it % 60 == 0 }
            if (divisible != null && divisible != 60
                && supports(encoders, size.width, size.height, divisible)
            ) {
                found += FeasibleTarget(
                    size.width,
                    size.height,
                    60,
                    divisible,
                    maxBitrate(encoders, size.width, size.height, divisible),
                )
            }
            // 120 fps playout from a 240 Hz sensor when 120 is not a fixed rate.
            if (240 in fixedRates && 120 !in fixedRates
                && supports(encoders, size.width, size.height, 240)
            ) {
                found += FeasibleTarget(
                    size.width,
                    size.height,
                    120,
                    240,
                    maxBitrate(encoders, size.width, size.height, 240),
                )
            }
        }
        return found.sortedWith(
            compareByDescending<FeasibleTarget> { it.width.toLong() * it.height }
                .thenBy { it.fps }
                .thenBy { it.sensorFps },
        )
    }

    private fun cameraInfo(): Array<String> {
        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            return emptyArray()
        }
        val manager = getSystemService(CameraManager::class.java) ?: return emptyArray()
        val encoders = h264EncoderLimits()
        return manager.cameraIdList.mapNotNull { id ->
            runCatching {
                val characteristics = manager.getCameraCharacteristics(id)
                val facing = when (characteristics.get(CameraCharacteristics.LENS_FACING)) {
                    CameraCharacteristics.LENS_FACING_FRONT -> "front"
                    CameraCharacteristics.LENS_FACING_BACK -> "back"
                    else -> "external"
                }
                val rotation = characteristics.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
                val targets = feasibleTargets(characteristics, encoders)
                Log.i("Shuttercast", "cameraInfo id=$id encoders=${encoders.size} targets=${targets.size} " +
                    targets.take(12).joinToString { "${it.width}x${it.height}@${it.fps}/${it.sensorFps}" })
                val largest = targets.maxByOrNull { it.width.toLong() * it.height }
                val width = largest?.width ?: 1280
                val height = largest?.height ?: 720
                val fps = largest?.fps ?: 30
                val label = when (facing) {
                    "front" -> "Front camera"
                    "back" -> "Back camera"
                    else -> "External camera"
                }
                val spec = targets.joinToString(";") {
                    "${it.width}:${it.height}:${it.fps}:${it.sensorFps}:${it.maxKbps}"
                }
                "$id|$label|$facing|$rotation|$width|$height|$fps|$spec"
            }.getOrElse {
                Log.w("Shuttercast", "cannot read camera $id", it)
                null
            }
        }.toTypedArray()
    }

    private companion object {
        const val PERMISSION_REQUEST = 1
    }
}
