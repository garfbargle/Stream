package com.stream.client

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.LinkedBlockingDeque

/**
 * Hardware H.264 decode straight onto the session Surface.
 *
 * Frames arrive AVCC (4-byte length-prefixed NALs) with an avcC config record.
 * MediaCodec wants Annex-B in-band or csd buffers: we set csd-0/csd-1 from the
 * avcC SPS/PPS and convert each frame's length prefixes to start codes in
 * place — a cheap header rewrite, not a copy of payload bytes.
 *
 * Freshness: the input path never queues more than [MAX_PENDING] frames; when
 * the decoder falls behind, the oldest pending frame is dropped and the
 * repair/ack machinery reports the real consumption to the host.
 */
class VideoDecoder(
    private val surface: Surface,
    private val onDecoded: (frameId: Int, queue: Int, decodeUs: Int) -> Unit,
    private val onPresented: (frameId: Int, echo: Int) -> Unit,
    private val onError: (lastGood: Int) -> Unit,
) {
    private var codec: MediaCodec? = null
    private data class Meta(val frameId: Int, val echo: Int, val t0Ns: Long)
    private val metas = ConcurrentHashMap<Long, Meta>()
    private val pending = LinkedBlockingDeque<Triple<ByteArray, Boolean, Meta>>(MAX_PENDING)
    @Volatile private var lastGood = 0
    @Volatile private var running = false
    private var feeder: Thread? = null

    fun configure(width: Int, height: Int, avcc: ByteArray) {
        release()
        val (sps, pps) = parseAvcc(avcc)
        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setByteBuffer("csd-0", ByteBuffer.wrap(annexB(sps)))
            setByteBuffer("csd-1", ByteBuffer.wrap(annexB(pps)))
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
        }
        val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        c.setCallback(object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
                // Handled by the feeder thread via the queue; get the buffer now.
                try {
                    val item = pending.takeFirst()
                    val buf = codec.getInputBuffer(index) ?: return
                    buf.put(item.first)
                    val ts = item.third.frameId.toLong() * 1000
                    metas[ts] = item.third
                    codec.queueInputBuffer(index, 0, item.first.size, ts, if (item.second) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                } catch (_: InterruptedException) {
                } catch (_: IllegalStateException) {
                }
            }

            override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                val meta = metas.remove(info.presentationTimeUs)
                if (meta != null) {
                    lastGood = meta.frameId
                    onDecoded(meta.frameId, pending.size, ((System.nanoTime() - meta.t0Ns) / 1000).toInt())
                }
                try {
                    // Render immediately: freshness beats vsync alignment here;
                    // SurfaceView presents at the next scanout.
                    codec.releaseOutputBuffer(index, true)
                } catch (_: IllegalStateException) { return }
                if (meta != null) onPresented(meta.frameId, meta.echo)
            }

            override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
                onError(lastGood)
            }

            override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {}
        })
        c.configure(fmt, surface, null, 0)
        c.start()
        codec = c
        running = true
    }

    /** Queue one AVCC frame; drops the oldest pending frame when saturated. */
    fun submit(frameId: Int, keyframe: Boolean, echo: Int, data: ByteArray) {
        if (!running) return
        avccToAnnexBInPlace(data)
        val item = Triple(data, keyframe, Meta(frameId, echo, System.nanoTime()))
        while (!pending.offerLast(item)) {
            pending.pollFirst() // newest wins
        }
    }

    fun reset() {
        pending.clear()
        metas.clear()
        try { codec?.flush() } catch (_: IllegalStateException) {}
    }

    fun release() {
        running = false
        pending.clear()
        metas.clear()
        codec?.let {
            try { it.stop() } catch (_: IllegalStateException) {}
            it.release()
        }
        codec = null
    }

    companion object {
        private const val MAX_PENDING = 2

        /** avcC → first SPS and first PPS (raw NAL bytes, no prefix). */
        fun parseAvcc(avcc: ByteArray): Pair<ByteArray, ByteArray> {
            require(avcc.size > 6) { "avcC too short" }
            var i = 5
            val numSps = avcc[i++].toInt() and 0x1F
            var sps = ByteArray(0)
            repeat(numSps) {
                val len = ((avcc[i].toInt() and 0xFF) shl 8) or (avcc[i + 1].toInt() and 0xFF); i += 2
                if (sps.isEmpty()) sps = avcc.copyOfRange(i, i + len)
                i += len
            }
            val numPps = avcc[i++].toInt() and 0xFF
            var pps = ByteArray(0)
            repeat(numPps) {
                val len = ((avcc[i].toInt() and 0xFF) shl 8) or (avcc[i + 1].toInt() and 0xFF); i += 2
                if (pps.isEmpty()) pps = avcc.copyOfRange(i, i + len)
                i += len
            }
            return sps to pps
        }

        fun annexB(nal: ByteArray): ByteArray = byteArrayOf(0, 0, 0, 1) + nal

        /** Rewrite 4-byte NAL length prefixes to Annex-B start codes in place. */
        fun avccToAnnexBInPlace(data: ByteArray) {
            var i = 0
            while (i + 4 <= data.size) {
                val len = ((data[i].toInt() and 0xFF) shl 24) or ((data[i + 1].toInt() and 0xFF) shl 16) or
                    ((data[i + 2].toInt() and 0xFF) shl 8) or (data[i + 3].toInt() and 0xFF)
                data[i] = 0; data[i + 1] = 0; data[i + 2] = 0; data[i + 3] = 1
                if (len <= 0) break
                i += 4 + len
            }
        }
    }
}
