package app.shuttercast

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.util.Log

/**
 * Enumerates real Android input devices through
 * AudioManager.getDevices(GET_DEVICES_INPUTS). The ids are AudioDeviceInfo.id
 * values; they are matched back when AudioRecord.setPreferredDevice selects a
 * source. Nothing is hardcoded beyond human-readable category labels for the
 * device types Android reports.
 */
object AudioInputCatalog {
    private const val TAG = "Shuttercast"

    data class InputDevice(val id: String, val name: String, val kind: String)

    fun devices(context: Context): List<InputDevice> {
        val manager = runCatching {
            context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        }.getOrNull() ?: return emptyList()
        val raw = runCatching {
            manager.getDevices(AudioManager.GET_DEVICES_INPUTS).toList()
        }.getOrElse { error ->
            Log.w(TAG, "cannot enumerate audio input devices", error)
            return emptyList()
        }
        val counts = mutableMapOf<String, Int>()
        return raw
            .filter { it.id >= 0 && it.type != AudioDeviceInfo.TYPE_UNKNOWN }
            .sortedBy { priority(it.type) }
            .map { device ->
                val kind = kind(device.type)
                val base = label(device)
                val seen = counts.getOrDefault(base, 0)
                counts[base] = seen + 1
                InputDevice(
                    id = device.id.toString(),
                    name = if (seen == 0) base else "$base ${seen + 1}",
                    kind = kind,
                )
            }
    }

    /** Encode as `id|name|kind` entries for Native.setAudioInputs. */
    fun encode(context: Context): Array<String> = devices(context).map { device ->
        val name = device.name.replace('|', ' ').replace('\n', ' ').trim()
        "${device.id}|$name|${device.kind}"
    }.toTypedArray()

    fun resolve(context: Context, inputId: String): AudioDeviceInfo? {
        if (inputId.isBlank()) return null
        val manager = runCatching {
            context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        }.getOrNull() ?: return null
        val inputs = runCatching {
            manager.getDevices(AudioManager.GET_DEVICES_INPUTS)
        }.getOrNull() ?: return null
        return inputs.firstOrNull { it.id.toString() == inputId }
    }

    private fun priority(type: Int): Int = when (type) {
        AudioDeviceInfo.TYPE_BUILTIN_MIC -> 0
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> 1
        AudioDeviceInfo.TYPE_WIRED_HEADSET -> 2
        AudioDeviceInfo.TYPE_USB_DEVICE,
        AudioDeviceInfo.TYPE_USB_HEADSET,
        AudioDeviceInfo.TYPE_USB_ACCESSORY -> 3
        else -> 4
    }

    private fun kind(type: Int): String = when (type) {
        AudioDeviceInfo.TYPE_BUILTIN_MIC -> "builtin_mic"
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "bluetooth"
        AudioDeviceInfo.TYPE_WIRED_HEADSET -> "wired_headset"
        AudioDeviceInfo.TYPE_USB_DEVICE,
        AudioDeviceInfo.TYPE_USB_HEADSET,
        AudioDeviceInfo.TYPE_USB_ACCESSORY -> "usb"
        AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
        AudioDeviceInfo.TYPE_AUX_LINE,
        AudioDeviceInfo.TYPE_LINE_ANALOG,
        AudioDeviceInfo.TYPE_LINE_DIGITAL -> "wired"
        else -> {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                type == AudioDeviceInfo.TYPE_BLE_HEADSET
            ) {
                "bluetooth"
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                type == AudioDeviceInfo.TYPE_BLE_SPEAKER
            ) {
                "bluetooth"
            } else {
                "other"
            }
        }
    }

    private fun label(device: AudioDeviceInfo): String {
        val base = when (device.type) {
            AudioDeviceInfo.TYPE_BUILTIN_MIC -> "Phone microphone"
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "Bluetooth headset"
            AudioDeviceInfo.TYPE_WIRED_HEADSET -> "Wired headset"
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES -> "Wired headphones"
            AudioDeviceInfo.TYPE_USB_DEVICE,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            AudioDeviceInfo.TYPE_USB_ACCESSORY -> "USB audio"
            AudioDeviceInfo.TYPE_AUX_LINE,
            AudioDeviceInfo.TYPE_LINE_ANALOG,
            AudioDeviceInfo.TYPE_LINE_DIGITAL -> "Wired audio"
            AudioDeviceInfo.TYPE_TELEPHONY -> "Phone audio"
            else -> {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                    (device.type == AudioDeviceInfo.TYPE_BLE_HEADSET ||
                        device.type == AudioDeviceInfo.TYPE_BLE_SPEAKER)
                ) {
                    "Bluetooth headset"
                } else {
                    "Audio input"
                }
            }
        }
        val product = runCatching { device.productName?.toString()?.trim().orEmpty() }
            .getOrDefault("")
            .take(48)
        if (product.isEmpty() || base.contains(product, ignoreCase = true)) {
            return base
        }
        return "$base · $product"
    }
}
