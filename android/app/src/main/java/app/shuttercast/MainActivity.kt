package app.shuttercast

import android.Manifest
import android.app.NativeActivity
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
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
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.net.Inet4Address
import java.net.NetworkInterface

class MainActivity : NativeActivity() {
    private var multicastLock: WifiManager.MulticastLock? = null
    private var networkCallbacks: List<ConnectivityManager.NetworkCallback> = emptyList()

    @Volatile
    private var advertisedAddress: String? = null
    private var audioPermissionKnown = false
    private var audioManager: AudioManager? = null
    private val audioDeviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            refreshAudioInputs()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            refreshAudioInputs()
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i("Shuttercast", "MainActivity.onCreate entry")
        Commands.context = applicationContext
        val requested = mutableListOf(
            Manifest.permission.CAMERA,
            Manifest.permission.RECORD_AUDIO,
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            requested += Manifest.permission.POST_NOTIFICATIONS
        }
        requestPermissions(requested.toTypedArray(), PERMISSION_REQUEST)
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        multicastLock = wifi.createMulticastLock("shuttercast-mdns").apply {
            setReferenceCounted(false)
            acquire()
        }
        // G08: publish the camera list before Native.start so the first Hello
        // advertises all device cameras (iQOO IDs 0, 1, 3).
        Log.i("Shuttercast", "MainActivity.onCreate calling Native.setCameraInfo/start")
        Native.setCameraInfo(cameraInfo())
        refreshAudioInputs()
        audioManager = getSystemService(AudioManager::class.java)
        runCatching {
            audioManager?.registerAudioDeviceCallback(
                audioDeviceCallback,
                Handler(Looper.getMainLooper()),
            )
        }.onFailure { Log.w("Shuttercast", "cannot observe audio devices", it) }
        val hasMic = packageManager.hasSystemFeature(PackageManager.FEATURE_MICROPHONE)
        val hasOpus = AudioCapture.hasOpusEncoder()
        val audioGranted = hasAudioPermission()
        audioPermissionKnown = audioGranted
        Log.i("Shuttercast", "audio capability: microphone=$hasMic opus=$hasOpus permission=$audioGranted")
        Native.setAudioCapability(hasMic && hasOpus)
        if (audioGranted) {
            Native.setAudioPermission(true)
        }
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
        refreshAudioInputs()
        val audioGranted = hasAudioPermission()
        if (audioGranted) {
            audioPermissionKnown = true
            Native.setAudioPermission(true)
        } else if (audioPermissionKnown) {
            Native.setAudioPermission(false)
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != PERMISSION_REQUEST) return
        val cameraGranted = permissionGranted(
            permissions,
            grantResults,
            Manifest.permission.CAMERA,
        )
        val audioGranted = permissionGranted(
            permissions,
            grantResults,
            Manifest.permission.RECORD_AUDIO,
        )
        audioPermissionKnown = true
        Native.setAudioPermission(audioGranted)
        Native.reportPermissionResult(requestCode, cameraGranted)
        if (cameraGranted) {
            Native.setCameraInfo(cameraInfo())
        }
    }

    private fun hasAudioPermission(): Boolean =
        checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED

    private fun refreshAudioInputs() {
        val inputs = AudioInputCatalog.encode(applicationContext)
        Log.i("Shuttercast", "audio inputs: ${inputs.joinToString { it.substringBefore('|') }}")
        Native.setAudioInputs(inputs)
    }

    private fun permissionGranted(
        permissions: Array<out String>,
        grantResults: IntArray,
        permission: String,
    ): Boolean = permissions.indices.any { index ->
        permissions[index] == permission &&
            grantResults.getOrNull(index) == PackageManager.PERMISSION_GRANTED
    }

    override fun onDestroy() {
        runCatching { audioManager?.unregisterAudioDeviceCallback(audioDeviceCallback) }
            .onFailure { Log.w("Shuttercast", "cannot unregister audio device callback", it) }
        audioManager = null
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
            val sensorRates = ranges
                .filter { it.upper > 30 }
                .map { it.upper }
                .distinct()
                .sorted()
            Log.i(
                "Shuttercast",
                "highSpeed size=${size.width}x${size.height} ranges=" +
                    ranges.joinToString { "[${it.lower},${it.upper}]" } +
                    " sensorRates=$sensorRates supported=" +
                    sensorRates.filter { supports(encoders, size.width, size.height, it) } +
                    " encoderRates=" +
                    listOf(30, 60, 120, 240).filter {
                        supports(encoders, size.width, size.height, it)
                    },
            )
            // Constrained high-speed sessions only accept one of the sensor's
            // high-speed rates (e.g. 120 on the I2127 1080p sensor, not [60,60]).
            // When the encoder supports 120/240 fps, also expose 60 fps playout
            // targets driven by the divisible HFR sensor rate.
            for (sensorRate in sensorRates) {
                if (!supports(encoders, size.width, size.height, sensorRate)) continue
                val bitrate = maxBitrate(encoders, size.width, size.height, sensorRate)
                found += FeasibleTarget(
                    size.width,
                    size.height,
                    sensorRate,
                    sensorRate,
                    bitrate,
                )
                for (playout in intArrayOf(60, 120)) {
                    if (playout < sensorRate && sensorRate % playout == 0) {
                        found += FeasibleTarget(
                            size.width,
                            size.height,
                            playout,
                            sensorRate,
                            bitrate,
                        )
                    }
                }
            }
            // Encoder-capability bridge: only fixed sensor high-speed rates
            // (e.g. 120/240) are valid for a two-surface constrained session.
            // Variable [30,120] ranges are preview-only and cannot encode 60.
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
        val listed = runCatching { manager.cameraIdList.toList() }.getOrDefault(emptyList())
        val ids = LinkedHashSet<String>()
        ids.addAll(listed)
        // Logical multi-camera devices only advertise their physical sensors
        // through CameraCharacteristics.physicalCameraIds. Include them so a
        // separately addressable macro / ultra-wide / telephoto sensor can be
        // selected instead of silently disappearing.
        for (id in listed) {
            runCatching {
                manager.getCameraCharacteristics(id).physicalCameraIds.orEmpty()
            }.onSuccess { physical ->
                Log.i("Shuttercast", "camera $id physicalIds=$physical")
                ids.addAll(physical)
            }.onFailure { Log.w("Shuttercast", "cannot read physical cameras for $id", it) }
        }
        // Some vivo/iQOO firmware hides auxiliary sensors from cameraIdList
        // while still allowing direct Camera2 access by numeric ID.
        for (candidate in 0..9) {
            ids.add(candidate.toString())
        }

        data class Entry(
            val id: String,
            val facing: String,
            val rotation: Int,
            val targets: List<FeasibleTarget>,
            val probe: CameraCatalog.Probe,
        )

        val entries = ids.mapNotNull { id ->
            runCatching {
                val ch = manager.getCameraCharacteristics(id)
                val caps = ch.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES) ?: intArrayOf()
                val depthOnly = caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_DEPTH_OUTPUT) &&
                    !caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_BACKWARD_COMPATIBLE)
                if (depthOnly) {
                    Log.i("Shuttercast", "cameraProbe id=$id skipped: depth-only output")
                    return@runCatching null
                }
                val facing = when (ch.get(CameraCharacteristics.LENS_FACING)) {
                    CameraCharacteristics.LENS_FACING_FRONT -> "front"
                    CameraCharacteristics.LENS_FACING_BACK -> "back"
                    else -> "external"
                }
                val rotation = ch.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
                val targets = feasibleTargets(ch, encoders)
                if (targets.isEmpty()) {
                    Log.i("Shuttercast", "cameraProbe id=$id skipped: no feasible H.264 targets")
                    return@runCatching null
                }
                val active = ch.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
                val pixel = ch.get(CameraCharacteristics.SENSOR_INFO_PIXEL_ARRAY_SIZE)
                val physical = ch.get(CameraCharacteristics.SENSOR_INFO_PHYSICAL_SIZE)
                val focal = ch.get(CameraCharacteristics.LENS_INFO_AVAILABLE_FOCAL_LENGTHS)
                    ?.firstOrNull() ?: 0f
                val minFocus = ch.get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE) ?: 0f
                val pixelWidth = pixel?.width ?: active?.width() ?: 0
                val pixelHeight = pixel?.height ?: active?.height() ?: 0
                val colorFilter = ch.get(CameraCharacteristics.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT)
                val probe = CameraCatalog.Probe(
                    id = id,
                    facing = facing,
                    pixelWidth = pixelWidth,
                    pixelHeight = pixelHeight,
                    sensorWidthMm = physical?.width ?: 0f,
                    sensorHeightMm = physical?.height ?: 0f,
                    focalLengthMm = focal,
                    minFocusDiopters = minFocus,
                    depthOnly = depthOnly,
                    monochrome = colorFilter == CameraMetadata.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT_MONO ||
                        colorFilter == CameraMetadata.SENSOR_INFO_COLOR_FILTER_ARRANGEMENT_NIR,
                )
                Entry(id, facing, rotation, targets, probe)
            }.onFailure {
                Log.d("Shuttercast", "camera id=$id unavailable: ${it.message}")
            }.getOrNull()
        }

        // Logical multi-camera IDs and their physical main sensor can report
        // identical characteristics. Keep only the first (listed) descriptor
        // instead of showing the same lens twice.
        data class SensorKey(
            val facing: String,
            val pixelWidth: Int,
            val pixelHeight: Int,
            val sensorWidth: Int,
            val sensorHeight: Int,
            val focalLength: Int,
            val minFocus: Int,
            val monochrome: Boolean,
        )
        val deduped = mutableListOf<Entry>()
        val seenSensors = mutableSetOf<SensorKey>()
        for (entry in entries) {
            val probe = entry.probe
            val key = SensorKey(
                facing = entry.facing,
                pixelWidth = probe.pixelWidth,
                pixelHeight = probe.pixelHeight,
                sensorWidth = (probe.sensorWidthMm * 100f).toInt(),
                sensorHeight = (probe.sensorHeightMm * 100f).toInt(),
                focalLength = (probe.focalLengthMm * 100f).toInt(),
                minFocus = (probe.minFocusDiopters * 100f).toInt(),
                monochrome = probe.monochrome,
            )
            if (!seenSensors.add(key)) {
                Log.i("Shuttercast", "cameraProbe id=${entry.id} skipped: duplicate of another logical/physical sensor")
                continue
            }
            deduped += entry
        }

        val byId = deduped.associateBy { it.id }
        Log.i(
            "Shuttercast",
            "camera probes: " + deduped.joinToString {
                val fov = CameraCatalog.fovDegrees(it.probe)
                "id=${it.id} facing=${it.facing} px=${it.probe.pixelWidth}x${it.probe.pixelHeight} " +
                    "sensor=${it.probe.sensorWidthMm}x${it.probe.sensorHeightMm}mm " +
                    "focal=${it.probe.focalLengthMm}mm fov=${"%.1f".format(fov)} " +
                    "minFocus=${it.probe.minFocusDiopters}D mono=${it.probe.monochrome} " +
                    "targets=${it.targets.size}"
            },
        )
        val classified = CameraCatalog.classify(deduped.map { it.probe })
        return classified.mapNotNull { camera ->
            val entry = byId[camera.id] ?: return@mapNotNull null
            val targets = entry.targets
            Log.i(
                "Shuttercast",
                "cameraInfo id=${camera.id} label=${camera.label} kind=${camera.kind} " +
                    "targets=${targets.size} " +
                    targets.take(12).joinToString { "${it.width}x${it.height}@${it.fps}/${it.sensorFps}" },
            )
            val largest = targets.maxByOrNull { it.width.toLong() * it.height }
            val width = largest?.width ?: 1280
            val height = largest?.height ?: 720
            val fps = largest?.fps ?: 30
            val spec = targets.joinToString(";") {
                "${it.width}:${it.height}:${it.fps}:${it.sensorFps}:${it.maxKbps}"
            }
            "${camera.id}|${camera.label}|${camera.facing}|${entry.rotation}|$width|$height|$fps|$spec"
        }.toTypedArray()
    }

    private companion object {
        const val PERMISSION_REQUEST = 1
    }
}
