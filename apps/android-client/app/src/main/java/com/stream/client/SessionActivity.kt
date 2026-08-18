package com.stream.client

import android.annotation.SuppressLint
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.os.Bundle
import android.view.*
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import org.json.JSONObject
import uniffi.stream_mobile.MobileCursorSink
import uniffi.stream_mobile.MobileModScheme
import uniffi.stream_mobile.MobileSession
import uniffi.stream_mobile.MobileVideoSink
import kotlin.math.roundToInt

/**
 * The remote desktop window. Under DeX this behaves like a desktop app window:
 * resizable, pointer-capture aware, physical-keyboard first. On touch screens
 * it offers direct-touch and trackpad modes.
 */
class SessionActivity : ComponentActivity(), MobileVideoSink, MobileCursorSink {

    private lateinit var app: StreamApp
    private var session: MobileSession? = null
    private lateinit var surfaceView: SurfaceView
    private lateinit var cursorView: CursorView
    private lateinit var statsView: TextView
    private lateinit var toolbar: LinearLayout
    private var decoder: VideoDecoder? = null

    // Stream geometry (video pixels) and its placement inside the view.
    @Volatile private var streamW = 0
    @Volatile private var streamH = 0
    private var pendingConfig: Triple<Int, Int, ByteArray>? = null

    private var pointerCaptured = false
    private var trackpadMode = false
    private var statsVisible = false
    private val statsTicker = android.os.Handler(android.os.Looper.getMainLooper())

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        app = application as StreamApp
        WindowCompat.setDecorFitsSystemWindows(window, false)

        val root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        surfaceView = SurfaceView(this)
        cursorView = CursorView(this)
        statsView = TextView(this).apply {
            typeface = android.graphics.Typeface.MONOSPACE
            textSize = 11f
            setTextColor(0xFFC6CDD6.toInt())
            setBackgroundColor(0xE0101318.toInt())
            setPadding(28, 20, 28, 20)
            visibility = View.GONE
        }
        toolbar = buildToolbar()
        root.addView(surfaceView, FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
        root.addView(cursorView, FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
        root.addView(statsView, FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.END).apply { topMargin = 24; rightMargin = 24 })
        root.addView(toolbar, FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.CENTER_HORIZONTAL))
        setContentView(root)

        // Immersive on phone/tablet; regular window under DeX.
        if (!PostureDetector.isDesktopMode(this)) {
            WindowInsetsControllerCompat(window, root).let {
                it.hide(WindowInsetsCompat.Type.systemBars())
                it.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
            trackpadMode = !PostureDetector.hasPointer()
        }

        session = try { app.core.openSession(this, this) } catch (e: Exception) { finish(); return }
        // Sensible default for a DeX keyboard driving a Mac host is applied in
        // settings later; identity by default.
        session?.setModScheme(MobileModScheme.IDENTITY)

        surfaceView.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                pendingConfig?.let { (w, h, csd) -> startDecoder(w, h, csd) }
            }
            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
                session?.resize(width.coerceAtMost(65535).toUShort(), height.coerceAtMost(65535).toUShort())
            }
            override fun surfaceDestroyed(holder: SurfaceHolder) {
                decoder?.release(); decoder = null
            }
        })
        surfaceView.isFocusable = true
        surfaceView.isFocusableInTouchMode = true
        surfaceView.requestFocus()
        bindPointerAndTouch()
    }

    // ------------------------------------------------------------ video sink

    override fun onConfig(width: UShort, height: UShort, extradata: ByteArray, annexB: Boolean) {
        streamW = width.toInt(); streamH = height.toInt()
        runOnUiThread {
            if (surfaceView.holder.surface?.isValid == true) startDecoder(streamW, streamH, extradata)
            else pendingConfig = Triple(streamW, streamH, extradata)
        }
    }

    override fun onFrame(frameId: UInt, keyframe: Boolean, echo: UInt, data: ByteArray) {
        decoder?.submit(frameId.toInt(), keyframe, echo.toInt(), data)
    }

    override fun onReset() {
        decoder?.reset()
    }

    private fun startDecoder(w: Int, h: Int, csd: ByteArray) {
        decoder?.release()
        decoder = VideoDecoder(
            surfaceView.holder.surface,
            onDecoded = { id, q, us -> session?.ackDecoded(id.toUInt(), q.coerceAtMost(255).toUByte(), us.toUInt()) },
            onPresented = { id, echo -> session?.ackPresented(id.toUInt(), echo.toUInt()) },
            onError = { lastGood -> session?.requestRepair(lastGood.toUInt()) },
        ).also { it.configure(w, h, csd) }
    }

    // ------------------------------------------------------------ cursor sink

    override fun onPosition(xNorm: Float, yNorm: Float, visible: Boolean, shapeId: UShort) {
        // Map stream-normalized coords through the same aspect-fit placement as input.
        if (streamW == 0) return
        val vw = surfaceView.width.toFloat(); val vh = surfaceView.height.toFloat()
        if (vw <= 0f || vh <= 0f) return
        val sc = minOf(vw / streamW, vh / streamH)
        val w = streamW * sc; val h = streamH * sc
        val px = (vw - w) / 2 + xNorm * w
        val py = (vh - h) / 2 + yNorm * h
        cursorView.position(px, py, visible && !pointerCaptured, shapeId.toInt())
    }

    override fun onShape(id: UShort, width: UShort, height: UShort, hotspotX: UShort, hotspotY: UShort, rgba: ByteArray) {
        cursorView.shape(id.toInt(), width.toInt(), height.toInt(), hotspotX.toInt(), hotspotY.toInt(), rgba)
    }

    // ------------------------------------------------------------ input

    /** Map a view-local point into normalized stream coordinates (aspect-fit). */
    private fun norm(x: Float, y: Float): Pair<UShort, UShort>? {
        if (streamW == 0) return null
        val vw = surfaceView.width.toFloat(); val vh = surfaceView.height.toFloat()
        val s = minOf(vw / streamW, vh / streamH)
        val w = streamW * s; val h = streamH * s
        val ox = (vw - w) / 2; val oy = (vh - h) / 2
        val u = (x - ox) / w; val v = (y - oy) / h
        if (u < 0f || u > 1f || v < 0f || v > 1f) return null
        return (u * 65535).roundToInt().toUShort() to (v * 65535).roundToInt().toUShort()
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun bindPointerAndTouch() {
        // Physical mouse / trackpad (SOURCE_MOUSE generic motion).
        surfaceView.setOnGenericMotionListener { _, e ->
            val s = session ?: return@setOnGenericMotionListener false
            when (e.actionMasked) {
                MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_MOVE -> {
                    if (pointerCaptured) {
                        var dx = 0f; var dy = 0f
                        for (i in 0 until e.historySize) {
                            dx += e.getHistoricalAxisValue(MotionEvent.AXIS_RELATIVE_X, i)
                            dy += e.getHistoricalAxisValue(MotionEvent.AXIS_RELATIVE_Y, i)
                        }
                        dx += e.getAxisValue(MotionEvent.AXIS_RELATIVE_X)
                        dy += e.getAxisValue(MotionEvent.AXIS_RELATIVE_Y)
                        if (dx != 0f || dy != 0f) s.mouseRel(dx.roundToInt().clamp16(), dy.roundToInt().clamp16())
                    } else {
                        norm(e.x, e.y)?.let { (x, y) -> s.mouseMove(x, y) }
                    }
                    true
                }
                MotionEvent.ACTION_SCROLL -> {
                    val v = e.getAxisValue(MotionEvent.AXIS_VSCROLL)
                    val h = e.getAxisValue(MotionEvent.AXIS_HSCROLL)
                    s.wheel((h * 120).roundToInt().clamp16(), (v * 120).roundToInt().clamp16(), false)
                    true
                }
                MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE -> {
                    val down = e.actionMasked == MotionEvent.ACTION_BUTTON_PRESS
                    val btn = when (e.actionButton) {
                        MotionEvent.BUTTON_PRIMARY -> 0
                        MotionEvent.BUTTON_SECONDARY -> 1
                        MotionEvent.BUTTON_TERTIARY -> 2
                        MotionEvent.BUTTON_BACK -> 3
                        MotionEvent.BUTTON_FORWARD -> 4
                        else -> return@setOnGenericMotionListener false
                    }
                    if (!pointerCaptured) norm(e.x, e.y)?.let { (x, y) -> s.mouseMove(x, y) }
                    s.mouseButton(btn.toUByte(), down)
                    true
                }
                else -> false
            }
        }

        // Pointer-capture events arrive on a separate listener.
        surfaceView.setOnCapturedPointerListener { _, e ->
            val s = session ?: return@setOnCapturedPointerListener false
            when (e.actionMasked) {
                MotionEvent.ACTION_MOVE -> {
                    s.mouseRel(e.getAxisValue(MotionEvent.AXIS_RELATIVE_X).takeIf { it != 0f }?.roundToInt()?.clamp16() ?: e.x.roundToInt().clamp16(),
                               e.getAxisValue(MotionEvent.AXIS_RELATIVE_Y).takeIf { it != 0f }?.roundToInt()?.clamp16() ?: e.y.roundToInt().clamp16())
                    true
                }
                MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE -> {
                    val down = e.actionMasked == MotionEvent.ACTION_BUTTON_PRESS
                    val btn = when (e.actionButton) {
                        MotionEvent.BUTTON_PRIMARY -> 0
                        MotionEvent.BUTTON_SECONDARY -> 1
                        MotionEvent.BUTTON_TERTIARY -> 2
                        MotionEvent.BUTTON_BACK -> 3
                        MotionEvent.BUTTON_FORWARD -> 4
                        else -> return@setOnCapturedPointerListener false
                    }
                    s.mouseButton(btn.toUByte(), down)
                    true
                }
                MotionEvent.ACTION_SCROLL -> {
                    s.wheel((e.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120).roundToInt().clamp16(),
                            (e.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120).roundToInt().clamp16(), false)
                    true
                }
                else -> false
            }
        }

        // Touch: direct or trackpad.
        var lastTrackpad: Pair<Float, Float>? = null
        surfaceView.setOnTouchListener { v, e ->
            val s = session ?: return@setOnTouchListener false
            if (e.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE) return@setOnTouchListener false
            if (trackpadMode) {
                when (e.actionMasked) {
                    MotionEvent.ACTION_DOWN -> lastTrackpad = e.x to e.y
                    MotionEvent.ACTION_MOVE -> {
                        if (e.pointerCount == 2) {
                            // two-finger scroll
                            lastTrackpad?.let { (lx, ly) ->
                                s.wheel(((e.x - lx) * 2).roundToInt().clamp16(), ((e.y - ly) * 2).roundToInt().clamp16(), true)
                            }
                            lastTrackpad = e.x to e.y
                        } else {
                            lastTrackpad?.let { (lx, ly) ->
                                s.mouseRel((e.x - lx).roundToInt().clamp16(), (e.y - ly).roundToInt().clamp16())
                            }
                            lastTrackpad = e.x to e.y
                        }
                    }
                    MotionEvent.ACTION_UP -> {
                        val dt = e.eventTime - e.downTime
                        if (dt < 180) { s.mouseButton(0u, true); s.mouseButton(0u, false) }
                        lastTrackpad = null
                    }
                }
            } else {
                val phase = when (e.actionMasked) {
                    MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> 0
                    MotionEvent.ACTION_MOVE -> 1
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> 2
                    MotionEvent.ACTION_CANCEL -> 3
                    else -> return@setOnTouchListener false
                }
                val idx = if (e.actionMasked == MotionEvent.ACTION_POINTER_DOWN || e.actionMasked == MotionEvent.ACTION_POINTER_UP) e.actionIndex else 0
                val range = if (phase == 1) 0 until e.pointerCount else idx..idx
                for (i in range) {
                    norm(e.getX(i), e.getY(i))?.let { (x, y) ->
                        s.touch((e.getPointerId(i) % 256).toUByte(), phase.toUByte(), x, y, (e.getPressure(i) * 255).roundToInt().coerceIn(0, 255).toUByte())
                    }
                }
            }
            v.performClick()
            true
        }
    }

    /** Physical keyboard: scan-code semantics, shortcuts, modifier passthrough. */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val s = session ?: return super.dispatchKeyEvent(event)
        // Client shortcuts: Ctrl+Alt+<key>, on key-down only.
        if (event.action == KeyEvent.ACTION_DOWN && event.isCtrlPressed && event.isAltPressed) {
            when (event.keyCode) {
                KeyEvent.KEYCODE_Q -> { endSession(); return true }
                KeyEvent.KEYCODE_D -> { toggleStats(); return true }
                KeyEvent.KEYCODE_P -> { releasePointer(); return true }
                KeyEvent.KEYCODE_T -> { toolbar.visibility = if (toolbar.visibility == View.VISIBLE) View.GONE else View.VISIBLE; return true }
            }
        }
        // Back key on phones exits unless a keyboard is attached (Escape shares the keycode source).
        if (event.keyCode == KeyEvent.KEYCODE_BACK && event.source and InputDevice.SOURCE_KEYBOARD != InputDevice.SOURCE_KEYBOARD) {
            if (event.action == KeyEvent.ACTION_UP) endSession()
            return true
        }
        val down = event.action == KeyEvent.ACTION_DOWN
        if (event.action == KeyEvent.ACTION_MULTIPLE && event.characters != null) {
            s.text(event.characters)
            return true
        }
        val id = s.key(
            event.scanCode.toUInt(), event.keyCode, down, event.repeatCount > 0,
            event.isShiftPressed, event.isCtrlPressed, event.isAltPressed, event.isMetaPressed,
        )
        if (id == 0u && down && event.unicodeChar != 0) {
            // Unmapped key with a printable character (IME-composed): send text.
            s.text(String(Character.toChars(event.unicodeChar)))
            return true
        }
        return if (id != 0u) true else super.dispatchKeyEvent(event)
    }

    // ------------------------------------------------------------ chrome

    private fun buildToolbar(): LinearLayout {
        fun btn(label: String, onClick: () -> Unit) = TextView(this).apply {
            text = label
            setTextColor(Color.WHITE)
            textSize = 12.5f
            setPadding(30, 18, 30, 18)
            setOnClickListener { onClick() }
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setBackgroundColor(0xE6161A1F.toInt())
            visibility = View.GONE
            addView(btn("Capture pointer") { capturePointer() })
            addView(btn("Trackpad") { trackpadMode = !trackpadMode })
            addView(btn("Stats") { toggleStats() })
            addView(btn("Keys: PC→Mac") { session?.setModScheme(MobileModScheme.PC_TO_MAC) })
            addView(btn("Disconnect") { endSession() })
        }
    }

    private fun capturePointer() {
        surfaceView.requestPointerCapture()
        pointerCaptured = true
    }

    private fun releasePointer() {
        surfaceView.releasePointerCapture()
        pointerCaptured = false
    }

    override fun onPointerCaptureChanged(hasCapture: Boolean) {
        pointerCaptured = hasCapture
    }

    private fun toggleStats() {
        statsVisible = !statsVisible
        statsView.visibility = if (statsVisible) View.VISIBLE else View.GONE
        if (statsVisible) pumpStats()
    }

    private fun pumpStats() {
        if (!statsVisible) return
        session?.let { s ->
            val j = JSONObject(s.statsJson())
            val host = j.optJSONObject("host") ?: JSONObject()
            statsView.text = buildString {
                append(j.optString("link")); append(" · "); append(j.optString("codec"))
                append("  "); append(j.optInt("width")); append("×"); append(j.optInt("height")); append('\n')
                append("rtt         %.1f ms\n".format(j.optDouble("rtt_ms")))
                append("interaction %.1f ms\n".format(j.optDouble("interaction_ms")))
                append("render      %.0f fps  decode %.0f\n".format(j.optDouble("render_fps"), j.optDouble("decode_fps")))
                append("bitrate     %.1f Mbps\n".format(j.optInt("recv_bitrate_kbps") / 1000.0))
                append("loss        %.2f %%  stale %d\n".format(j.optDouble("packet_loss_pct"), j.optInt("frames_dropped_stale")))
                append("host enc    %.1f ms @ %.0f fps".format(host.optDouble("encode_ms"), host.optDouble("encode_fps")))
            }
        }
        statsTicker.postDelayed({ pumpStats() }, 500)
    }

    private fun endSession() {
        session?.disconnect("user disconnected")
        finish()
    }

    override fun onPause() {
        super.onPause()
        // Focus left this window: release held keys on the host.
        session?.releaseAll()
    }

    override fun onDestroy() {
        super.onDestroy()
        decoder?.release()
        session?.disconnect("window closed")
        session = null
    }
}

private fun Int.clamp16(): Short = coerceIn(-32768, 32767).toShort()

/** Locally rendered remote cursor: zero video-latency pointer feedback. */
class CursorView(ctx: android.content.Context) : View(ctx) {
    private data class Shape(val bmp: Bitmap, val hx: Int, val hy: Int)
    private val shapes = HashMap<Int, Shape>()
    @Volatile private var xN = 0.5f
    @Volatile private var yN = 0.5f
    @Volatile private var visible = false
    @Volatile private var shapeId = 0
    private val fallback = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE; setShadowLayer(3f, 0f, 0f, Color.BLACK) }

    init { setLayerType(LAYER_TYPE_HARDWARE, null) }

    /** view-space pixel coordinates */
    fun position(x: Float, y: Float, vis: Boolean, shape: Int) {
        xN = x; yN = y; visible = vis; shapeId = shape
        postInvalidateOnAnimation()
    }

    fun shape(id: Int, w: Int, h: Int, hx: Int, hy: Int, rgba: ByteArray) {
        if (w <= 0 || h <= 0 || rgba.size < w * h * 4) return
        val bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
        bmp.copyPixelsFromBuffer(java.nio.ByteBuffer.wrap(rgba))
        shapes[id] = Shape(bmp, hx, hy)
        postInvalidateOnAnimation()
    }

    override fun onDraw(canvas: Canvas) {
        if (!visible) return
        val s = shapes[shapeId]
        if (s != null) canvas.drawBitmap(s.bmp, xN - s.hx, yN - s.hy, null)
        else canvas.drawCircle(xN, yN, 6f, fallback)
    }
}
