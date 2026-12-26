package app.remoterminator

import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

class Run(val col: Int, val text: String, val fg: Int, val bg: Int, val attr: Int)

/** One consistent picture of the terminal, as the laptop computed it. */
class Screen(
    val rows: Int, val cols: Int, val lines: List<List<Run>>, val curRow: Int, val curCol: Int, val cursor: Boolean,
    val alt: Boolean, val appKeys: Boolean, val back: Int, val depth: Int, val title: String, val exit: Int?,
    /** 0 the program ignores the mouse, 1 and 2 it wants wheel events (see [Encode.wheel]), -1 the agent is too old to say. */
    val mouse: Int = -1,
) {
    fun text() = lines.joinToString("\n") { l ->
        buildString { for (r in l) { while (length < r.col) append(' '); append(r.text) } }.trimEnd()
    }.trimEnd()

    /** Applies the changed rows the laptop sent. */
    fun next(v: JSONObject): Screen {
        val rows = v.getInt("rows")
        val l = MutableList(rows) { lines.getOrElse(it) { emptyList() } }
        val ch = v.optJSONArray("lines")
        for (i in 0 until (ch?.length() ?: 0)) {
            val row = ch!!.getJSONArray(i)
            val runs = row.getJSONArray(1)
            if (row.getInt(0) < rows) l[row.getInt(0)] = List(runs.length()) { j -> runs.getJSONArray(j).run { Run(getInt(0), getString(1), getInt(2), getInt(3), getInt(4)) } }
        }
        val c = v.getJSONArray("cur")
        return Screen(rows, v.getInt("cols"), l, c.getInt(0), c.getInt(1), v.getBoolean("show"), v.getBoolean("alt"), v.getBoolean("app"),
            v.getInt("back"), v.getInt("depth"), v.optString("title"), if (v.isNull("exit")) null else v.getInt("exit"), v.optInt("mouse", -1))
    }
    companion object {
        val EMPTY = Screen(0, 0, emptyList(), 0, 0, false, false, false, 0, 0, "", null)
    }
}

enum class Key { UP, DOWN, RIGHT, LEFT, HOME, END, PGUP, PGDN, DEL, INS, TAB, ENTER, ESC, BACK }

/** What a real terminal would send for a key. */
object Encode {
    fun key(k: Key, ctrl: Boolean, alt: Boolean, shift: Boolean, app: Boolean): String {
        val m = 1 + (if (shift) 1 else 0) + (if (alt) 2 else 0) + (if (ctrl) 4 else 0)
        fun letter(c: Char) = if (m > 1) "\u001b[1;$m$c" else if (app) "\u001bO$c" else "\u001b[$c"
        fun tilde(n: Int) = if (m > 1) "\u001b[$n;$m~" else "\u001b[$n~"
        val esc = if (alt) "\u001b" else ""
        return when (k) {
            Key.UP -> letter('A'); Key.DOWN -> letter('B'); Key.RIGHT -> letter('C'); Key.LEFT -> letter('D')
            Key.HOME -> letter('H'); Key.END -> letter('F')
            Key.INS -> tilde(2); Key.DEL -> tilde(3); Key.PGUP -> tilde(5); Key.PGDN -> tilde(6)
            Key.TAB -> if (shift) "\u001b[Z" else "$esc\t"
            Key.ENTER -> "$esc\r"; Key.ESC -> "$esc\u001b"; Key.BACK -> esc + if (ctrl) "\b" else "\u007f"
        }
    }
    /** One notch of a mouse wheel at a cell counted from 0. */
    fun wheel(up: Boolean, col: Int, row: Int, mouse: Int): String {
        val b = if (up) 64 else 65
        // The original encoding is one byte per number; 94 keeps those bytes plain ASCII.
        fun byte(n: Int) = (n.coerceAtMost(94) + 32).toChar()
        return if (mouse == 1) "\u001b[<$b;${col + 1};${row + 1}M" else "\u001b[M${byte(b)}${byte(col + 1)}${byte(row + 1)}"
    }
    fun text(s: String, ctrl: Boolean, alt: Boolean): String {
        val t = s.replace('\n', '\r')
        if (t.isEmpty() || !(ctrl || alt)) return t
        // A modifier belongs to one key press, so only to the first character.
        val c = t[0]
        val first = if (!ctrl) c.toString() else when (c) {
            in 'a'..'z', in '@'..'_' -> (c.code and 0x1f).toChar().toString()
            ' ', '2' -> "\u0000"; '/', '7', '-' -> "\u001f"; '?', '8' -> "\u007f"
            '3' -> "\u001b"; '4' -> "\u001c"; '5' -> "\u001d"; '6' -> "\u001e"
            else -> c.toString()
        }
        return (if (alt) "\u001b" else "") + first + t.substring(1)
    }
}

sealed interface Link {
    object Connecting : Link
    object Online : Link
    class Down(val error: Exception) : Link
    /** The laptop no longer trusts this phone. */
    object Denied : Link
}

/**
 * Keeps one shell on the phone for as long as the app wants it, across every kind of interruption. The
 * shell itself lives on the laptop, so a lost connection loses nothing.
 */
class TermLink(
    private val laptop: Laptop, private val key: Signer, @Volatile private var term: Long?,
    private val onLink: (Link) -> Unit, private val onScreen: (Screen) -> Unit, private val onTerm: (Long) -> Unit,
) {
    @Volatile private var stopped = false
    @Volatile private var conn: Conn? = null
    @Volatile private var size: Pair<Int, Int>? = null
    @Volatile private var typed = 0L
    private val kicks = LinkedBlockingQueue<Unit>(1)
    // Sending happens off the main thread and in order.
    private val out = Executors.newSingleThreadExecutor()
    private val loop = Thread(::run, "terminal").apply { isDaemon = true }

    fun start() = apply { loop.start() }
    fun stop() {
        stopped = true
        kick()
        val c = conn
        Thread { c?.close() }.start()
        out.shutdown()
    }
    /** The network changed or the user is waiting: try again now. */
    fun kick() { kicks.offer(Unit) }

    fun resize(cols: Int, rows: Int) {
        if (size == cols to rows) return
        size = cols to rows
        kick()
        post { it.send(JSONObject().put("t", "size").put("cols", cols).put("rows", rows)) }
    }
    fun input(s: String) {
        if (s.isEmpty()) return
        if (typed == 0L) typed = now()
        post { it.write(Conn.TERM_INPUT, s.toByteArray()) }
    }
    fun paste(s: String) = post { it.send(JSONObject().put("t", "paste").put("text", s)) }
    fun view(back: Int) = post { it.send(JSONObject().put("t", "view").put("back", back)) }

    private fun now() = System.nanoTime() / 1_000_000
    private fun post(f: (Conn) -> Unit) {
        val c = conn ?: return
        if (!stopped) runCatching { out.execute { try { f(c) } catch (e: Exception) { c.close() } } }
    }

    private fun run() {
        var pause = 400L
        while (!stopped) {
            val sz = size
            if (sz == null) { kicks.poll(1, TimeUnit.SECONDS); continue }
            onLink(Link.Connecting)
            try {
                val args = JSONObject().put("cols", sz.first).put("rows", sz.second)
                term?.let { args.put("term", it) }
                val c = Conn.open(laptop, key, "terminal", args)
                conn = c
                if (stopped) { c.close(); return }
                term = c.ok.getLong("term").also(onTerm)
                size?.let { if (it != sz) c.send(JSONObject().put("t", "size").put("cols", it.first).put("rows", it.second)) }
                pause = 400
                typed = 0
                onLink(Link.Online)
                listen(c)
            } catch (e: Refused) {
                if (stopped) return
                when (e.code) {
                    "gone" -> { term = null; continue } // the laptop restarted; begin a fresh shell
                    "denied" -> { onLink(Link.Denied); return }
                    else -> onLink(Link.Down(e))
                }
            } catch (e: Exception) {
                if (stopped) return
                onLink(Link.Down(e))
            } finally {
                conn?.close()
                conn = null
            }
            kicks.clear()
            kicks.poll(pause, TimeUnit.MILLISECONDS)
            pause = (pause * 2).coerceAtMost(8000)
        }
    }

    private fun listen(c: Conn) {
        var screen = Screen.EMPTY
        var heard = now()
        var pinged = 0L
        while (!stopped) {
            val f = c.read(1000)
            if (f != null) {
                heard = now(); pinged = 0; typed = 0
                if (f.kind == Conn.JSON) f.json().let { if (it.optString("t") == "screen") { screen = screen.next(it); onScreen(screen) } }
                continue
            }
            // Typing with no answer is suspicious; so is long silence. Ask before giving up.
            val t = typed
            if (pinged == 0L && (t != 0L && now() - t > 1500 || now() - heard > 25000)) {
                pinged = now()
                post { it.send(JSONObject().put("t", "ping")) }
            } else if (pinged != 0L && now() - pinged > 6000) throw IOException("no answer")
        }
    }
}
