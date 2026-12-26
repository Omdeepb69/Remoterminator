package app.remoterminator

import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import java.io.File

/** Runs the real screens against a real agent and saves what they look like. */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "w411dp-h891dp-xhdpi", application = android.app.Application::class)
class ScreensTest {
    private fun idle(ms: Long = 60) { Thread.sleep(ms); shadowOf(Looper.getMainLooper()).idleFor(java.time.Duration.ofMillis(ms)) }
    private fun until(what: String, f: () -> Boolean) { val end = System.currentTimeMillis() + 12000; while (!f()) { if (System.currentTimeMillis() > end) fail(what); idle() } }
    private fun shot(a: ComponentActivity, name: String) {
        repeat(8) { idle() }
        val v = a.window.decorView
        val b = Bitmap.createBitmap(v.width, v.height, Bitmap.Config.ARGB_8888)
        v.draw(Canvas(b))
        File(System.getenv("RT_SHOTS") ?: return, "$name.png").outputStream().use { b.compress(Bitmap.CompressFormat.PNG, 90, it) }
    }
    private fun find(v: View): TerminalView? = v as? TerminalView ?: (v as? ViewGroup)?.let { g -> (0 until g.childCount).firstNotNullOfOrNull { find(g.getChildAt(it)) } }

    private fun swipe(t: TerminalView, dy: Float) {
        val s = android.os.SystemClock.uptimeMillis(); val x = t.width / 2f; val y = t.height / 2f
        fun ev(a: Int, i: Int) = android.view.MotionEvent.obtain(s, s + i * 40L, a, x, y + dy * i / 10, 0).let { t.dispatchTouchEvent(it); it.recycle() }
        ev(android.view.MotionEvent.ACTION_DOWN, 0)
        for (i in 1..10) ev(android.view.MotionEvent.ACTION_MOVE, i)
        // Resting before lifting makes this a drag, not a fling.
        for (i in 11..16) android.view.MotionEvent.obtain(s, s + i * 40L, android.view.MotionEvent.ACTION_MOVE, x, y + dy, 0).let { t.dispatchTouchEvent(it); it.recycle() }
        android.view.MotionEvent.obtain(s, s + 700, android.view.MotionEvent.ACTION_UP, x, y + dy, 0).let { t.dispatchTouchEvent(it); it.recycle() }
    }

    @Test fun setupThenTerminal() {
        val link = System.getenv("RT_LINK2").orEmpty()
        assumeTrue(link.isNotEmpty())
        val c = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val a = c.get()
        val me = TestSigner()
        val hub = Hub(a.applicationContext, { me })
        a.setContent { Root(hub) }
        hub.onShow()
        shot(a, "1-setup")
        hub.pair("https://example.com"); until("bad code explained") { hub.problem != null }
        hub.pair(link); until("pairs") { hub.laptop != null }
        until("online") { hub.link is Link.Online && hub.screen.rows > 10 }
        val t = find(a.window.decorView)!!
        val ic = t.onCreateInputConnection(android.view.inputmethod.EditorInfo())
        // A keyboard that composes words, then corrects one.
        ic.setComposingText("ech", 1); ic.setComposingText("echo", 1); ic.commitText("echo", 1); ic.commitText(" ", 1)
        ic.setComposingText("helo", 1); ic.commitText("hello", 1); ic.performEditorAction(0)
        until("composed text arrives corrected") { hub.screen.text().lines().any { it.trim() == "hello" } }
        hub.input("clear; ls --color=always -C / | head -12; printf '\\e[1;32mgood\\e[0m \\e[33mwarn\\e[0m \\e[41m bad \\e[0m \\e[4munder\\e[0m \\e[2mdim\\e[0m \\e[38;5;208morange\\e[0m ─┬─ 日本 done%s\\n' X\r")
        until("colours") { "doneX" in hub.screen.text() }
        shot(a, "2-terminal")
        hub.input("seq 1 300\r"); until("history") { hub.screen.depth > 200 && "300" in hub.screen.text() }
        hub.view(100); until("scrolled back") { hub.screen.back == 100 }
        shot(a, "3-history")
        hub.view(0); until("back to now") { hub.screen.back == 0 }
        swipe(t, 400f); until("a finger scrolls history") { hub.screen.back in 5..40 }
        swipe(t, -900f); until("and returns") { hub.screen.back == 0 }
        // A full-screen program that tracks the mouse, as Claude Code does, prints what it receives.
        fun keys(modes: String) = "clear; printf '\\e[?1049h$modes'; stty -echo -icanon; echo ready; timeout 3 cat -v; stty sane; printf '\\e[?1000l\\e[?1006l\\e[?1049l'; echo closed-\$((1+1))\r"
        hub.input(keys("\\e[?1000h\\e[?1006h")); until("mouse program") { hub.screen.alt && hub.screen.mouse != 0 && "ready" in hub.screen.text() }
        // Older agents cannot say that the mouse is wanted.
        val (up, down) = if (hub.screen.mouse == 1) "^[[<64;" to "^[[<65;" else "^[[5~" to "^[[6~"
        val far = if (hub.screen.mouse == 1) 400f else t.height * .45f
        swipe(t, far); until("wheel up") { up in hub.screen.text() }
        assertFalse("arrows sent to a mouse program", "^[[A" in hub.screen.text() || "^[OA" in hub.screen.text())
        swipe(t, -far); until("wheel down") { down in hub.screen.text() }
        until("mouse program ends") { !hub.screen.alt && "closed-2" in hub.screen.text() }
        val old = hub.screen.mouse < 0
        hub.input(keys("")); until("plain program") { hub.screen.alt && hub.screen.mouse <= 0 && "ready" in hub.screen.text() }
        swipe(t, far); until("arrows") { (if (old) up else "^[[A") in hub.screen.text() }
        until("plain program ends") { !hub.screen.alt && "closed-2" in hub.screen.text() }
        // Animated titles, as Claude Code sets, once cost a connection each.
        repeat(6) { idle() }
        val asked = hub.refreshes
        hub.input("for i in 1 2 3 4 5 6 7 8 9 10; do for g in '*' '+' '.'; do printf \"\\e]2;\$g working \$i\\a\"; sleep .1; done; done; echo spun-\$((1+1))\r")
        until("spinner ran") { "spun-2" in hub.screen.text() }
        assertTrue("${hub.refreshes - asked} refreshes for 30 titles", hub.refreshes - asked <= 2)
        hub.input("sleep 30\r"); idle(400)
        val first = hub.current!!
        hub.open(null); until("second shell") { hub.current != null && hub.current != first && hub.link is Link.Online && hub.shells.size >= 2 }
        hub.open(first); until("back in the first") { hub.link is Link.Online && "sleep 30" in hub.screen.text() }
        // Phone goes into the pocket and comes back.
        hub.onHide(); idle(200); hub.onShow()
        until("resumes the same shell") { hub.link is Link.Online && hub.current == first }
        ProcessBuilder("kill", "-STOP", System.getenv("RT_PID")).start().waitFor()
        hub.input("x"); until("notices a dead connection") { hub.link !is Link.Online }
        repeat(20) { idle() }
        shot(a, "4-lost")
        ProcessBuilder("kill", "-CONT", System.getenv("RT_PID")).start().waitFor()
        until("recovers by itself") { hub.link is Link.Online && hub.current == first }
        hub.forget(); shot(a, "5-forgotten"); assertNull(hub.laptop)
        c.destroy()
    }
}
