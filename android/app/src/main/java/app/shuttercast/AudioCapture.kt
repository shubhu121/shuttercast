package app.shuttercast

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.media.MediaRecorder
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.ShortBuffer
import kotlin.math.roundToInt

/**
 * Phone microphone capture -> 20 ms Opus packets on a dedicated
 * `shuttercast-audio` HandlerThread.
 *
 * Capture is 48 kHz mono PCM16 (960 samples / 1920 bytes per frame) and the
 * encoder is Android's `audio/opus` MediaCodec when the device exposes one.
 * The v2 wire capability only carries Opus: AAC would not be negotiated by the
 * receiver, so when no Opus encoder exists (platform codecs start at API 29,
 * some vendor ROMs omit them) we surface `audio_codec_unavailable` instead of
 * silently sending an incompatible stream. A bundled libopus NDK encoder can
 * later be slotted behind the same [Native.pushAudio] handoff.
 */
class AudioCapture(private val context: Context) {
    companion object {
        private const val TAG = "Shuttercast"
        private const val MIME = "audio/opus"
        const val SAMPLE_RATE = 48_000
        const val CHANNELS = 1
        const val FRAME_MS = 20
        const val SAMPLES_PER_FRAME = SAMPLE_RATE * FRAME_MS / 1000
        const val PCM_BYTES_PER_FRAME = SAMPLES_PER_FRAME * 2
        private const val MIN_BITRATE_KBPS = 6
        private const val MAX_BITRATE_KBPS = 510
        private const val INPUT_TIMEOUT_US = 10_000L
        private const val MAX_INPUT_BYTES = 4_096
        private const val STOP_JOIN_TIMEOUT_MS = 500L

        private val AUDIO_SOURCES = intArrayOf(
            MediaRecorder.AudioSource.MIC,
            MediaRecorder.AudioSource.VOICE_RECOGNITION,
            MediaRecorder.AudioSource.UNPROCESSED,
            MediaRecorder.AudioSource.VOICE_COMMUNICATION,
            MediaRecorder.AudioSource.CAMCORDER,
        )

        /** True when this device exposes an Opus encoder supporting 48 kHz mono. */
        fun hasOpusEncoder(): Boolean = findOpusEncoderName() != null

        private fun findOpusEncoderName(): String? {
            val codecs = runCatching {
                MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
                    info.isEncoder && info.supportedTypes.any { it.equals(MIME, ignoreCase = true) }
                }
            }.getOrNull() ?: return null
            return codecs.firstOrNull { info ->
                val caps = runCatching { info.getCapabilitiesForType(MIME) }.getOrNull()
                    ?: return@firstOrNull false
                val audio = caps.audioCapabilities ?: return@firstOrNull false
                audio.isSampleRateSupported(SAMPLE_RATE) &&
                    audio.maxInputChannelCount >= CHANNELS
            }?.name
        }
    }

    private class Session {
        @Volatile var active = true
        @Volatile var record: AudioRecord? = null
        @Volatile var codec: MediaCodec? = null
        var thread: HandlerThread? = null
        var handler: Handler? = null
    }

    @Volatile private var muted = false
    @Volatile private var gain = 1.0f
    @Volatile private var preferredInputId: String = ""
    private val controlLock = Any()
    private var session: Session? = null

    /** Start capture/encode in lockstep with a video stream. */
    fun start(bitrateKbps: Int) {
        synchronized(controlLock) {
            stopCurrentLocked()
            if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                report(
                    "audio_permission_denied",
                    "Microphone permission denied; grant RECORD_AUDIO to stream audio",
                )
                return
            }
            val clampedBitrate = bitrateKbps.coerceIn(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
            val worker = HandlerThread("shuttercast-audio", Process.THREAD_PRIORITY_AUDIO).apply {
                start()
            }
            val current = Session().apply {
                thread = worker
                handler = Handler(worker.looper)
            }
            synchronized(this) {
                session = current
            }
            current.handler?.post { captureLoop(current, clampedBitrate) }
        }
    }

    /** Stop capture and release AudioRecord/MediaCodec. */
    fun stop() {
        synchronized(controlLock) {
            stopCurrentLocked()
        }
    }

    private fun stopCurrentLocked() {
        val current = synchronized(this) {
            val existing = session
            session = null
            existing
        } ?: return
        current.active = false
        // Unblock AudioRecord.read(READ_BLOCKING); the capture thread releases
        // both resources in its own finally block.
        runCatching { current.record?.stop() }
        val thread = current.thread
        if (thread != null && thread !== Thread.currentThread()) {
            // Wait briefly for AudioRecord/MediaCodec release so a fast camera
            // restart does not race the old session for the microphone.
            runCatching { thread.join(STOP_JOIN_TIMEOUT_MS) }
            if (thread.isAlive) {
                Log.w(TAG, "AudioCapture: capture thread still stopping after ${STOP_JOIN_TIMEOUT_MS}ms")
            }
        }
        Native.reportAudioCaptureState(false)
    }

    fun setMuted(value: Boolean) {
        muted = value
    }

    fun setGain(value: Float) {
        if (value.isFinite() && value >= 0f) {
            gain = value
        }
    }

    /** Select a source from AudioInputCatalog; "" restores system default/auto. */
    fun setPreferredInput(inputId: String) {
        val normalized = inputId.trim()
        val previous = preferredInputId
        if (previous == normalized) return
        preferredInputId = normalized
        val device = if (normalized.isEmpty()) {
            null
        } else {
            AudioInputCatalog.resolve(context, normalized).also { resolved ->
                if (resolved == null) {
                    Log.w(TAG, "AudioCapture: requested input $normalized is unavailable; falling back to default")
                }
            }
        }
        synchronized(controlLock) {
            val record = synchronized(this) { session?.record }
            if (record != null && (device != null || previous.isNotEmpty())) {
                applyPreferredDevice(record, device)
            }
        }
    }

    private fun captureLoop(current: Session, bitrateKbps: Int) {
        var localCodec: MediaCodec? = null
        val pcm = ByteArray(PCM_BYTES_PER_FRAME)
        val pcmSamples = ByteBuffer.wrap(pcm).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer()
        val info = MediaCodec.BufferInfo()
        try {
            if (!current.active) return
            localCodec = try {
                createEncoder(bitrateKbps) ?: run {
                    report(
                        "audio_codec_unavailable",
                        "No Opus encoder (audio/opus) is available on this phone; audio was not started",
                    )
                    return
                }
            } catch (error: Exception) {
                report("audio_codec_unavailable", "Cannot create the Opus encoder", error)
                return
            }
            current.codec = localCodec
            if (!current.active) return
            localCodec.start()
            if (!current.active) return

            var sourceStart = 0
            var lastReadError: Int? = null
            var captureState = false
            while (current.active && sourceStart < AUDIO_SOURCES.size) {
                val created = createRecord(sourceStart)
                if (created == null) break
                var localRecord = created.first
                val sourceIndex = created.second
                val source = AUDIO_SOURCES[sourceIndex]
                sourceStart = sourceIndex + 1
                current.record = localRecord
                var retryNextSource = false
                try {
                    if (!current.active) break
                    localRecord.startRecording()
                    if (!current.active) break
                    if (localRecord.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
                        Log.w(
                            TAG,
                            "AudioCapture: AudioRecord did not start for source=$source; trying next source",
                        )
                        retryNextSource = true
                    } else {
                        val routed = runCatching { localRecord.routedDevice }.getOrNull()
                        if (!captureState) {
                            Native.reportAudioCaptureState(true)
                            captureState = true
                        }
                        Log.i(
                            TAG,
                            "AudioCapture: started 48 kHz mono PCM16 -> Opus ${bitrateKbps}kbps " +
                                "codec=${localCodec.name} source=$source " +
                                "routed=${routed?.id}/${routed?.productName}",
                        )
                        while (current.active) {
                            var filled = 0
                            while (filled < PCM_BYTES_PER_FRAME) {
                                if (!current.active) break
                                val read = localRecord.read(
                                    pcm,
                                    filled,
                                    PCM_BYTES_PER_FRAME - filled,
                                    AudioRecord.READ_BLOCKING,
                                )
                                if (read <= 0) {
                                    if (!current.active) break
                                    if (read < 0) {
                                        lastReadError = read
                                        Log.w(
                                            TAG,
                                            "AudioCapture: microphone read failed error=$read " +
                                                "source=$source; trying next source",
                                        )
                                        retryNextSource = true
                                    }
                                    break
                                }
                                filled += read
                            }
                            if (!current.active) break
                            if (retryNextSource) break
                            if (filled < PCM_BYTES_PER_FRAME) continue

                            val timestampUs = System.nanoTime() / 1000
                            val currentGain = gain
                            if (currentGain != 1.0f) {
                                applyGain(pcmSamples, currentGain)
                            }
                            val inputIndex = localCodec.dequeueInputBuffer(INPUT_TIMEOUT_US)
                            if (inputIndex >= 0) {
                                val input = localCodec.getInputBuffer(inputIndex)
                                if (input != null) {
                                    input.clear()
                                    input.put(pcm, 0, PCM_BYTES_PER_FRAME)
                                    localCodec.queueInputBuffer(
                                        inputIndex,
                                        0,
                                        PCM_BYTES_PER_FRAME,
                                        timestampUs,
                                        0,
                                    )
                                }
                            } else {
                                Log.w(TAG, "AudioCapture: no input buffer available, dropping one frame")
                            }
                            if (!drainEncoder(localCodec, info)) {
                                retryNextSource = false
                                return
                            }
                        }
                    }
                } finally {
                    runCatching { localRecord.stop() }
                    runCatching { localRecord.release() }
                    current.record = null
                }
                if (!current.active) break
                if (!retryNextSource) break
            }
            if (current.active) {
                when {
                    lastReadError != null -> report(
                        "audio_record_failed",
                        "Microphone read failed (AudioRecord error $lastReadError)",
                    )
                    !captureState -> report(
                        "audio_record_failed",
                        "Cannot initialize the microphone at 48 kHz mono PCM16",
                    )
                }
            }
        } catch (error: SecurityException) {
            report("audio_permission_denied", "The RECORD_AUDIO permission is missing", error)
        } catch (error: Exception) {
            if (current.active) {
                report("audio_capture_failed", "Audio capture failed", error)
            }
        } finally {
            current.record = null
            current.codec = null
            runCatching { localCodec?.stop() }
            runCatching { localCodec?.release() }
            current.thread?.quitSafely()
            val owned = synchronized(this@AudioCapture) {
                if (session === current) {
                    session = null
                    true
                } else {
                    false
                }
            }
            if (owned) {
                Native.reportAudioCaptureState(false)
            }
            Log.i(TAG, "AudioCapture: stopped")
        }
    }

    private fun createEncoder(bitrateKbps: Int): MediaCodec? {
        val name = findOpusEncoderName() ?: return null
        val format = MediaFormat.createAudioFormat(MIME, SAMPLE_RATE, CHANNELS).apply {
            setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps * 1000)
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(PCM_BYTES_PER_FRAME, MAX_INPUT_BYTES))
        }
        val encoder = MediaCodec.createByCodecName(name)
        try {
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        } catch (error: Exception) {
            runCatching { encoder.release() }
            throw error
        }
        Log.i(TAG, "AudioCapture: using Opus encoder $name at ${bitrateKbps}kbps")
        return encoder
    }

    private fun createRecord(startIndex: Int): Pair<AudioRecord, Int>? {
        val minBuffer = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBuffer <= 0) {
            Log.e(TAG, "AudioCapture: invalid min buffer size $minBuffer")
            return null
        }
        val bufferSize = maxOf(minBuffer, PCM_BYTES_PER_FRAME * 4)
        val preferred = preferredInputId
            .takeIf { it.isNotEmpty() }
            ?.let { id ->
                AudioInputCatalog.resolve(context, id).also { resolved ->
                    if (resolved == null) {
                        Log.w(
                            TAG,
                            "AudioCapture: preferred input $id is unavailable; using default",
                        )
                    }
                }
            }
        for (index in startIndex until AUDIO_SOURCES.size) {
            val source = AUDIO_SOURCES[index]
            var candidate: AudioRecord? = null
            try {
                val format = AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                    .build()
                candidate = AudioRecord.Builder()
                    .setAudioSource(source)
                    .setAudioFormat(format)
                    .setBufferSizeInBytes(bufferSize)
                    .build()
                if (candidate.state == AudioRecord.STATE_INITIALIZED) {
                    if (preferred != null) {
                        applyPreferredDevice(candidate, preferred)
                    }
                    Log.i(
                        TAG,
                        "AudioCapture: AudioRecord source=$source buffer=$bufferSize " +
                            "preferred=${preferred?.id}/${preferred?.productName}",
                    )
                    return candidate to index
                }
                runCatching { candidate.release() }
            } catch (error: Exception) {
                Log.w(TAG, "AudioCapture: audio source $source unavailable", error)
                runCatching { candidate?.release() }
            }
        }
        return null
    }

    private fun applyPreferredDevice(record: AudioRecord, device: AudioDeviceInfo?): Boolean {
        val applied = runCatching { record.setPreferredDevice(device) }.getOrElse { error ->
            Log.w(TAG, "AudioCapture: setPreferredDevice failed", error)
            false
        }
        val label = device?.let { "${it.id}/${it.productName}" } ?: "system default"
        Log.i(TAG, "AudioCapture: preferred input=$label accepted=$applied")
        return applied
    }

    private fun drainEncoder(codec: MediaCodec, info: MediaCodec.BufferInfo): Boolean {
        while (true) {
            val outputIndex = codec.dequeueOutputBuffer(info, 0)
            when {
                outputIndex == MediaCodec.INFO_TRY_AGAIN_LATER -> return true
                outputIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    Log.i(TAG, "AudioCapture: output format ${codec.outputFormat}")
                    continue
                }
                outputIndex >= 0 -> {
                    try {
                        val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                        if (!isConfig && info.size > 0 && !muted) {
                            val buffer = codec.getOutputBuffer(outputIndex)
                            if (buffer == null || info.offset < 0 ||
                                info.offset + info.size > buffer.capacity()
                            ) {
                                Log.w(
                                    TAG,
                                    "AudioCapture: invalid output buffer offset=${info.offset} " +
                                        "size=${info.size}",
                                )
                            } else {
                                buffer.position(info.offset)
                                Native.pushAudio(
                                    buffer,
                                    info.size,
                                    info.presentationTimeUs,
                                    info.flags,
                                )
                            }
                        }
                    } catch (error: Exception) {
                        report("audio_push_failed", "Cannot hand an Opus packet to the sender", error)
                        return false
                    } finally {
                        codec.releaseOutputBuffer(outputIndex, false)
                    }
                }
                else -> return true
            }
        }
    }

    private fun applyGain(samples: ShortBuffer, factor: Float) {
        for (index in 0 until samples.limit()) {
            val scaled = (samples.get(index) * factor)
                .roundToInt()
                .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt())
            samples.put(index, scaled.toShort())
        }
    }

    private fun report(code: String, message: String, error: Throwable? = null) {
        Log.e(TAG, "AudioCapture $code: $message", error)
        val detail = error?.let { ": ${it.message ?: it.javaClass.simpleName}" }.orEmpty()
        Commands.reportError(code, "$message$detail")
    }
}
