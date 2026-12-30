package app.shuttercast

import kotlin.math.atan2
import kotlin.math.max

/**
 * Enumerates and names Android Camera2 sensors. Camera2 has no explicit
 * "macro"/"telephoto" enum, so auxiliary lenses are classified from focal
 * length, field of view, close-focus distance, sensor size and resolution.
 */
object CameraCatalog {
    data class Probe(
        val id: String,
        val facing: String,
        val pixelWidth: Int,
        val pixelHeight: Int,
        val sensorWidthMm: Float,
        val sensorHeightMm: Float,
        val focalLengthMm: Float,
        val minFocusDiopters: Float,
        val depthOnly: Boolean,
        val monochrome: Boolean = false,
    )

    data class Discovered(
        val id: String,
        val facing: String,
        val label: String,
        val kind: String,
    )

    fun classify(probes: List<Probe>): List<Discovered> {
        val result = mutableListOf<Discovered>()
        for (facing in listOf("back", "front", "external")) {
            val group = probes.filter { it.facing == facing }
            if (group.isEmpty()) continue
            val main = group.maxWithOrNull(
                compareBy<Probe> { sensorScore(it) }
                    .thenBy { pixelArea(it) }
                    .thenBy { it.id }
            ) ?: continue
            result += Discovered(main.id, facing, mainLabel(facing), "main")
            val extras = group
                .filter { it.id != main.id }
                .map { it to classifyKind(it, main) }
                .sortedWith(compareBy({ kindPriority(it.second) }, { it.first.id }))
            val counts = mutableMapOf<String, Int>()
            for ((probe, kind) in extras) {
                val count = (counts[kind] ?: 0) + 1
                counts[kind] = count
                val base = auxiliaryLabel(facing, kind)
                val label = if (count == 1) base else "$base $count"
                result += Discovered(probe.id, facing, label, kind)
            }
        }
        return result
    }

    fun fovDegrees(probe: Probe): Float {
        val sensor = max(probe.sensorWidthMm, probe.sensorHeightMm)
        if (sensor <= 0f || probe.focalLengthMm <= 0f) return 0f
        return (2.0 * atan2(sensor / 2.0, probe.focalLengthMm.toDouble()) *
            180.0 / Math.PI).toFloat()
    }

    private fun classifyKind(probe: Probe, main: Probe): String {
        if (probe.depthOnly) return "depth"
        if (probe.monochrome) return "monochrome"
        val fov = fovDegrees(probe)
        val mainFov = fovDegrees(main)
        val hasFov = fov > 0f && mainFov > 0f
        val focal = probe.focalLengthMm
        val mainFocal = main.focalLengthMm
        val hasFocal = focal > 0f && mainFocal > 0f

        if ((hasFov && fov >= mainFov * 1.15f) ||
            (!hasFov && hasFocal && focal <= mainFocal * 0.86f)
        ) {
            return "ultra_wide"
        }
        if ((hasFov && fov <= mainFov * 0.84f) ||
            (!hasFov && hasFocal && focal >= mainFocal * 1.25f)
        ) {
            return "telephoto"
        }
        val area = pixelArea(probe)
        val mainArea = pixelArea(main)
        val narrowEnoughForMacro = !hasFov || fov >= mainFov * 0.82f
        if (probe.minFocusDiopters >= 8f && narrowEnoughForMacro) {
            return "macro"
        }
        if (narrowEnoughForMacro && mainArea > 0L && area > 0L && area <= mainArea * 0.35) {
            return "macro"
        }
        return "auxiliary"
    }

    private fun pixelArea(probe: Probe): Long =
        probe.pixelWidth.toLong() * probe.pixelHeight.toLong()

    private fun sensorScore(probe: Probe): Float =
        if (probe.sensorWidthMm > 0f && probe.sensorHeightMm > 0f) {
            probe.sensorWidthMm * probe.sensorHeightMm
        } else {
            pixelArea(probe).toFloat()
        }

    private fun mainLabel(facing: String): String = when (facing) {
        "front" -> "Front camera"
        "back" -> "Back camera"
        else -> "External camera"
    }

    private fun auxiliaryLabel(facing: String, kind: String): String {
        val base = when (kind) {
            "ultra_wide" -> "Ultra-wide"
            "telephoto" -> "Telephoto"
            "macro" -> "Macro"
            "monochrome" -> "Mono"
            "depth" -> "Depth"
            else -> "Auxiliary"
        }
        return when (facing) {
            "front" -> "Front ${base.lowercase()}"
            "external" -> "External $base"
            else -> base
        }
    }

    private fun kindPriority(kind: String): Int = when (kind) {
        "ultra_wide" -> 1
        "telephoto" -> 2
        "macro" -> 3
        "monochrome" -> 4
        "auxiliary" -> 5
        else -> 6
    }
}
