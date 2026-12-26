package app.remoterminator

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.text.InputType
import android.util.TypedValue
import android.view.GestureDetector
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.OverScroller
import androidx.core.content.res.ResourcesCompat
import kotlin.math.abs
import kotlin.math.ceil

/** Ubuntu's own terminal colours, so this looks like the terminal on the laptop. Dark blue is lifted to stay legible. */
object Palette {
    const val BACK = 0xFF300A24.toInt()
    const val TEXT = 0xFFFFFFFF.toInt()
    private val base = intArrayOf(0x171421, 0xE0444E, 0x26A269, 0xB98A5E, 0x5B8FE8, 0xB967CE, 0x2AA1B3, 0xD0CFCC, 0x8B8893, 0xF66151, 0x33DA7A, 0xE9AD0C, 0x7FB0FF, 0xD58BDE, 0x33C7DE, 0xFFFFFF)
    private fun level(v: Int): Int = if (v == 0) 0 else 55 + v * 40
    private fun rgb(r: Int, g: Int, b: Int): Int = (r shl 16) or (g shl 8) or b
    fun of(c: Int): Int {
        val v = when {
            c >= 0x1000000 -> c and 0xFFFFFF
            c < 16 -> base[c]
            c < 232 -> rgb(level((c - 16) / 36), level((c - 16) / 6 % 6), level((c - 16) % 6))
            else -> (8 + (c - 232) * 10).let { rgb(it, it, it) }
        }
        return v or 0xFF000000.toInt()
    }
}

@SuppressLint("ViewConstructor")
class TerminalView(ctx: Context, private val hub: Hub, private val mods: Mods, private val onCopy: () -> Unit) : View(ctx) {
    private val regular = ResourcesCompat.getFont(ctx, R.font.mono)
    private val bold = ResourcesCompat.getFont(ctx, R.font.mono_bold)
    private val ink = Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG).apply { typeface = regular }
    private val fill = Paint()
    private var cw = 1f
    private var ch = 1f
    private var base = 0f
    private var sp = 0f
    private var scr = Screen.EMPTY
    private var online = false
    private var back = 0
    private var carry = 0f
    private val fling = OverScroller(ctx)
    private var flingY = 0
    private var atX = 0f
    private var atY = 0f

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        contentDescription = "Terminal"
    }

    fun show(s: Screen, on: Boolean, size: Float) {
        // While scrolling, the finger is ahead of the laptop's answer; otherwise the laptop is right.
        if (s !== scr && fling.isFinished && !dragging) back = s.back
        scr = s; online = on
        if (size != sp) { sp = size; measureFont() }
        invalidate()
    }
    private fun measureFont() {
        ink.textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, sp, resources.displayMetrics)
        cw = ink.measureText("M")
        val f = ink.fontMetrics
        ch = ceil(f.descent - f.ascent)
        base = -f.ascent
        fit()
    }
    private fun fit() {
        if (width > 0 && height > 0 && sp > 0) hub.resize((width / cw).toInt().coerceIn(10, 400), (height / ch).toInt().coerceIn(3, 200))
    }
    override fun onSizeChanged(w: Int, h: Int, ow: Int, oh: Int) = fit()

    override fun onDraw(c: Canvas) {
        // Compose does not clip embedded views; without this the tabs above get painted over.
        c.clipRect(0, 0, width, height)
        c.drawColor(Palette.BACK)
        // Keep the cursor's end in view for the moment between the keyboard opening and the laptop's redraw.
        val over = (scr.rows * ch - height).coerceAtLeast(0f)
        val need = ((scr.curRow + 2) * ch - height).coerceAtLeast(0f)
        c.translate(0f, -minOf(over, need))
        val dimAll = if (online) 255 else 110
        for ((i, l) in scr.lines.withIndex()) {
            val y = i * ch
            for (r in l) {
                var fg = if (r.fg < 0) Palette.TEXT else Palette.of(if (r.attr and 1 != 0 && r.fg < 8) r.fg + 8 else r.fg)
                var bg = if (r.bg < 0) Palette.BACK else Palette.of(r.bg)
                if (r.attr and 16 != 0) { val t = fg; fg = bg; bg = t }
                val x = r.col * cw
                if (bg != Palette.BACK) {
                    val cells = if (r.attr and 32 != 0) 2 else r.text.codePointCount(0, r.text.length)
                    fill.color = bg; fill.alpha = dimAll
                    c.drawRect(x, y, x + cells * cw + .5f, y + ch, fill)
                }
                ink.typeface = if (r.attr and 1 != 0) bold else regular
                ink.color = fg
                ink.alpha = if (r.attr and 2 != 0) dimAll * 6 / 10 else dimAll
                ink.isUnderlineText = r.attr and 8 != 0
                ink.textSkewX = if (r.attr and 4 != 0) -.2f else 0f
                if (r.text.all { it.code < 0x250 }) c.drawText(r.text, x, y + base, ink)
                else {
                    // Fallback fonts have other widths; pin each character to its cell.
                    var k = 0; var col = 0
                    while (k < r.text.length) {
                        val n = Character.charCount(r.text.codePointAt(k))
                        c.drawText(r.text, k, if (r.attr and 32 != 0) r.text.length else k + n, x + col * cw, y + base, ink)
                        if (r.attr and 32 != 0) break
                        k += n; col++
                    }
                }
            }
        }
        if (scr.cursor && scr.exit == null) {
            val x = scr.curCol * cw; val y = scr.curRow * ch
            fill.color = 0xFF33DA7A.toInt(); fill.alpha = if (online && hasFocus()) 170 else 70
            c.drawRect(x, y, x + cw, y + ch, fill)
        }
    }

    // Touch: tap for the keyboard, drag for history, pinch for size, hold to copy.
    private var dragging = false
    private val scale = ScaleGestureDetector(ctx, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
        override fun onScale(d: ScaleGestureDetector): Boolean {
            val want = sp * d.scaleFactor
            if (abs(want - sp) < .4f) return false
            hub.font(want)
            return true
        }
    })
    private val gestures = GestureDetector(ctx, object : GestureDetector.SimpleOnGestureListener() {
        override fun onDown(e: MotionEvent): Boolean { fling.forceFinished(true); carry = 0f; atX = e.x; atY = e.y; return true }
        override fun onSingleTapUp(e: MotionEvent): Boolean { performClick(); return true }
        override fun onScroll(a: MotionEvent?, b: MotionEvent, dx: Float, dy: Float): Boolean {
            if (scale.isInProgress || b.pointerCount > 1) return false
            dragging = true
            scrollBy(-dy)
            return true
        }
        override fun onFling(a: MotionEvent?, b: MotionEvent, vx: Float, vy: Float): Boolean {
            // Arrow and page keys may do more than scroll, so only a finger on the glass sends those.
            if (scr.alt && scr.mouse < 1) return false
            flingY = 0
            fling.fling(0, 0, 0, vy.toInt(), 0, 0, -1_000_000, 1_000_000)
            postInvalidateOnAnimation()
            return true
        }
        override fun onLongPress(e: MotionEvent) { performHapticFeedback(HapticFeedbackConstants.LONG_PRESS); onCopy() }
    })
    /**
     * Positive pulls older lines into view. Programs that track the mouse get its wheel. Other full-screen
     * programs get arrow keys, or page keys when an older agent cannot say which kind they are.
     */
    private fun scrollBy(px: Float) {
        carry += px
        val step = when { scr.alt && scr.mouse < 0 -> ch * scr.rows * PAGE; else -> ch }
        val n = (carry / step).toInt()
        if (n == 0) return
        carry -= n * step
        if (scr.mouse > 0) {
            val col = (atX / cw).toInt().coerceIn(0, scr.cols - 1); val row = (atY / ch).toInt().coerceIn(0, scr.rows - 1)
            hub.input(Encode.wheel(n > 0, col, row, scr.mouse).repeat(abs(n).coerceAtMost(12)))
        } else if (scr.alt && scr.mouse < 0) hub.input(Encode.key(if (n > 0) Key.PGUP else Key.PGDN, false, false, false, scr.appKeys))
        else if (scr.alt) hub.input(Encode.key(if (n > 0) Key.UP else Key.DOWN, false, false, false, scr.appKeys).repeat(abs(n).coerceAtMost(12)))
        else {
            val to = (back + n).coerceIn(0, scr.depth)
            if (to != back) { back = to; hub.view(to) }
        }
    }
    private companion object {
        /** How much of the screen Claude Code moves for a page key. For the wheel it moves one line a notch. */
        const val PAGE = .4f
    }
    override fun computeScroll() {
        if (fling.computeScrollOffset()) {
            scrollBy((fling.currY - flingY).toFloat()); flingY = fling.currY
            postInvalidateOnAnimation()
        }
    }
    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(e: MotionEvent): Boolean {
        scale.onTouchEvent(e)
        gestures.onTouchEvent(e)
        if (e.actionMasked == MotionEvent.ACTION_UP || e.actionMasked == MotionEvent.ACTION_CANCEL) dragging = false
        return true
    }
    override fun performClick(): Boolean {
        super.performClick()
        requestFocus()
        context.getSystemService(InputMethodManager::class.java).showSoftInput(this, 0)
        return true
    }

    private fun type(s: String) {
        if (s.isEmpty()) return
        hub.input(Encode.text(s, mods.ctrl.on, mods.alt.on))
        mods.used()
    }
    fun press(k: Key, shift: Boolean = false, ctrl: Boolean = false, alt: Boolean = false) {
        hub.input(Encode.key(k, ctrl || mods.ctrl.on, alt || mods.alt.on, shift, scr.appKeys))
        mods.used()
    }

    override fun onCheckIsTextEditor() = true
    override fun onCreateInputConnection(o: EditorInfo): InputConnection {
        // This type makes keyboards send plain keys: no suggestions, no learning from what is typed (passwords included).
        o.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        o.imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        return object : BaseInputConnection(this, false) {
            /** Some keyboards still compose words. Send them as typed and correct with backspaces. */
            private var composing = ""
            private fun become(t: String) {
                val same = composing.commonPrefixWith(t).length
                val gone = composing.substring(same)
                hub.input("\u007f".repeat(gone.codePointCount(0, gone.length)))
                type(t.substring(same))
                composing = t
            }
            override fun setComposingText(t: CharSequence, p: Int): Boolean { become(t.toString()); return true }
            override fun commitText(t: CharSequence, p: Int): Boolean { become(t.toString()); composing = ""; return true }
            override fun finishComposingText(): Boolean { composing = ""; return true }
            override fun deleteSurroundingText(before: Int, after: Int): Boolean {
                repeat(before) { press(Key.BACK) }
                repeat(after) { press(Key.DEL) }
                composing = ""
                return true
            }
            override fun sendKeyEvent(e: KeyEvent): Boolean {
                if (e.action == KeyEvent.ACTION_DOWN) composing = ""
                return dispatchKeyEvent(e)
            }
            override fun performEditorAction(a: Int): Boolean { press(Key.ENTER); return true }
        }
    }
    override fun onKeyDown(code: Int, e: KeyEvent): Boolean {
        val k = when (code) {
            KeyEvent.KEYCODE_DPAD_UP -> Key.UP; KeyEvent.KEYCODE_DPAD_DOWN -> Key.DOWN
            KeyEvent.KEYCODE_DPAD_LEFT -> Key.LEFT; KeyEvent.KEYCODE_DPAD_RIGHT -> Key.RIGHT
            KeyEvent.KEYCODE_MOVE_HOME -> Key.HOME; KeyEvent.KEYCODE_MOVE_END -> Key.END
            KeyEvent.KEYCODE_PAGE_UP -> Key.PGUP; KeyEvent.KEYCODE_PAGE_DOWN -> Key.PGDN
            KeyEvent.KEYCODE_DEL -> Key.BACK; KeyEvent.KEYCODE_FORWARD_DEL -> Key.DEL; KeyEvent.KEYCODE_INSERT -> Key.INS
            KeyEvent.KEYCODE_TAB -> Key.TAB; KeyEvent.KEYCODE_ESCAPE -> Key.ESC
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> Key.ENTER
            else -> null
        }
        if (k != null) { press(k, e.isShiftPressed, e.isCtrlPressed, e.isAltPressed); return true }
        val u = e.getUnicodeChar(e.metaState and (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_LEFT_ON or KeyEvent.META_ALT_ON).inv())
        if (e.isSystem || u == 0 || u and android.view.KeyCharacterMap.COMBINING_ACCENT != 0) return super.onKeyDown(code, e)
        hub.input(Encode.text(String(Character.toChars(u)), e.isCtrlPressed || mods.ctrl.on, e.isAltPressed || mods.alt.on))
        mods.used()
        return true
    }
}
