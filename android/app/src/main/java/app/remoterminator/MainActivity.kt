package app.remoterminator

import android.content.ClipData
import android.content.ClipboardManager
import android.os.Bundle
import android.view.HapticFeedbackConstants
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicText
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private val Ground = Color(Palette.BACK)
private val Raised = Color(0xFF4A2540)
private val Paper = Color.White
private val Faint = Color(0xFFCBB5C4)
private val Live = Color(0xFF33DA7A)
private val Warn = Color(0xFFFFB454)
private val Mono = FontFamily(Font(R.font.mono), Font(R.font.mono_bold, FontWeight.Bold))

/** Ctrl and Alt: one tap applies to the next key, a second tap holds it, a third lets go. */
class Mod { var state by mutableIntStateOf(0); val on get() = state > 0; fun tap() { state = (state + 1) % 3 } }
class Mods { val ctrl = Mod(); val alt = Mod(); fun used() { for (m in listOf(ctrl, alt)) if (m.state == 1) m.state = 0 } }

class MainActivity : ComponentActivity() {
    private val hub get() = (application as App).hub
    override fun onCreate(b: Bundle?) {
        super.onCreate(b)
        enableEdgeToEdge(SystemBarStyle.dark(0), SystemBarStyle.dark(0))
        setContent { Root(hub) }
    }
    override fun onStart() { super.onStart(); hub.onShow() }
    override fun onStop() { super.onStop(); hub.onHide() }
}

@Composable fun Root(hub: Hub) {
    Box(Modifier.fillMaxSize().background(Ground).windowInsetsPadding(WindowInsets.safeDrawing)) {
        if (hub.laptop == null) Setup(hub) else Terminal(hub)
    }
}

@Composable private fun Words(s: String, size: Int = 16, color: Color = Paper, mono: Boolean = false, bold: Boolean = false, m: Modifier = Modifier, lines: Int = Int.MAX_VALUE) =
    BasicText(s, m, TextStyle(color, size.sp, if (bold) FontWeight.Bold else FontWeight.Normal, fontFamily = if (mono) Mono else FontFamily.Default, lineHeight = (size * 1.4f).sp), maxLines = lines, overflow = TextOverflow.Ellipsis)

@Composable private fun Action(s: String, strong: Boolean = true, enabled: Boolean = true, onClick: () -> Unit) = Box(
    Modifier.heightIn(min = 52.dp).clip(RoundedCornerShape(10.dp)).background(if (strong) (if (enabled) Paper else Faint) else Raised)
        .clickable(enabled, role = Role.Button, onClick = onClick).padding(horizontal = 20.dp, vertical = 14.dp), Alignment.Center,
) { Words(s, 16, if (strong) Ground else Paper, bold = true) }

@Composable private fun Setup(hub: Hub) {
    var on by remember { mutableStateOf(hub.tailscaleOn()) }
    var paste by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) { while (true) { on = hub.tailscaleOn(); delay(1000) } }
    val scan = rememberLauncherForActivityResult(ScanContract()) { r -> r.contents?.let(hub::pair) }
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 24.dp, vertical = 32.dp), Arrangement.spacedBy(14.dp)) {
        Words("Connect to your laptop", 28, bold = true)
        Spacer(Modifier.height(10.dp))

        Words("1. Sign in to Tailscale", 19, bold = true)
        if (on) Words("Tailscale is connected.", 16, Live)
        else {
            Words("It carries the connection from any network. Sign in with the account your laptop uses.", 16, Faint)
            Action("Sign in with Tailscale") { hub.openTailscale() }
        }
        Spacer(Modifier.height(18.dp))

        Words("2. Pair with the laptop", 19, bold = true)
        Words("In a terminal on the laptop, run:", 16, Faint)
        Words("remoterminator pair", 17, Live, mono = true)
        Action(if (hub.pairing) "Pairing…" else "Scan the code", strong = on, enabled = !hub.pairing) {
            hub.problem = null
            scan.launch(ScanOptions().setDesiredBarcodeFormats(ScanOptions.QR_CODE).setBeepEnabled(false).setOrientationLocked(false).setPrompt("Point at the code on the laptop"))
        }
        val p = paste
        if (p == null) Box(Modifier.heightIn(min = 48.dp).clickable(role = Role.Button) { paste = "" }, Alignment.CenterStart) { Words("Paste the link instead", 16, Faint) }
        else {
            BasicTextField(p, { paste = it }, Modifier.fillMaxWidth().clip(RoundedCornerShape(10.dp)).background(Raised).padding(16.dp).semantics { contentDescription = "Pairing link" },
                textStyle = TextStyle(Paper, 14.sp, fontFamily = Mono), cursorBrush = SolidColor(Live), maxLines = 4)
            Action("Pair", enabled = p.isNotBlank() && !hub.pairing) { hub.pair(p) }
        }
        hub.problem?.let { Words(it, 16, Warn) }
    }
}

@Composable private fun Terminal(hub: Hub) {
    val mods = remember { Mods() }
    var copying by remember { mutableStateOf<String?>(null) }
    var menu by remember { mutableStateOf(false) }
    var view by remember { mutableStateOf<TerminalView?>(null) }
    val ctx = LocalContext.current
    val clip = remember { ctx.getSystemService(ClipboardManager::class.java) }
    Column(Modifier.fillMaxSize()) {
        Tabs(hub) { menu = !menu }
        if (menu) Row(Modifier.fillMaxWidth().background(Raised).horizontalScroll(rememberScrollState())) {
            @Composable fun item(s: String, f: () -> Unit) = Box(Modifier.height(48.dp).clickable(role = Role.Button) { menu = false; f() }.padding(horizontal = 16.dp), Alignment.Center) { Words(s, 15) }
            item("Paste") { clip.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(ctx)?.toString()?.let(hub::paste) }
            item("Copy text") { copying = hub.screen.text() }
            item("Close shell") { hub.current?.let(hub::close) }
            item("Forget laptop") { hub.forget() }
        }
        Status(hub)
        Box(Modifier.weight(1f).fillMaxWidth()) {
            AndroidView({ c -> TerminalView(c, hub, mods) { copying = hub.screen.text() }.also { view = it } }, Modifier.fillMaxSize()) { it.show(hub.screen, hub.link is Link.Online, hub.fontSp) }
            if (hub.screen.back > 0) Box(Modifier.align(Alignment.BottomEnd).padding(12.dp).clip(RoundedCornerShape(10.dp)).background(Paper).clickable(role = Role.Button) { hub.view(0) }.padding(horizontal = 16.dp, vertical = 13.dp)) {
                Words("Back to now", 14, Ground, bold = true)
            }
        }
        Keys(mods) { k, text -> if (k != null) view?.press(k) else if (text != null) { hub.input(Encode.text(text, mods.ctrl.on, mods.alt.on)); mods.used() } }
    }
    copying?.let { t ->
        BackHandler { copying = null }
        Column(Modifier.fillMaxSize().background(Ground)) {
            Row(Modifier.fillMaxWidth().padding(8.dp), Arrangement.spacedBy(8.dp)) {
                Action("Copy all") { clip.setPrimaryClip(ClipData.newPlainText("Terminal", t)); copying = null }
                Action("Done", strong = false) { copying = null }
            }
            SelectionContainer(Modifier.weight(1f).verticalScroll(rememberScrollState())) { Words(t, 13, mono = true, m = Modifier.fillMaxWidth().padding(12.dp)) }
        }
    }
}

@Composable private fun Tabs(hub: Hub, onMenu: () -> Unit) = Row(Modifier.fillMaxWidth().height(48.dp), verticalAlignment = Alignment.CenterVertically) {
    val s: ScrollState = rememberScrollState()
    Row(Modifier.weight(1f).horizontalScroll(s)) {
        for (t in hub.shells) {
            val me = t.id == hub.current
            Column(Modifier.widthIn(min = 64.dp).height(48.dp).clickable(role = Role.Tab) { if (!me) hub.open(t.id) }.padding(horizontal = 14.dp), Arrangement.Center, Alignment.CenterHorizontally) {
                Words(t.title, 14, if (me) Paper else Faint, mono = true, bold = me, lines = 1, m = Modifier.widthIn(max = 140.dp))
                Box(Modifier.padding(top = 4.dp).size(24.dp, 3.dp).background(if (me) Live else Color.Transparent))
            }
        }
    }
    @Composable fun key(s: String, d: String, f: () -> Unit) = Box(Modifier.size(48.dp).clickable(role = Role.Button, onClick = f).semantics { contentDescription = d }, Alignment.Center) { Words(s, 20) }
    key("+", "New shell") { hub.open(null) }
    key("⋮", "Menu", onMenu)
}

/** Says nothing while all is well, and nothing during the blink of an ordinary reconnect. */
@Composable private fun Status(hub: Hub) {
    val l = hub.link
    var down by remember { mutableStateOf<Exception?>(null) }
    var slow by remember { mutableStateOf(false) }
    LaunchedEffect(l) { if (l is Link.Down) down = l.error else if (l is Link.Online) down = null }
    LaunchedEffect(l is Link.Online) { slow = false; delay(900); slow = true }
    @Composable fun bar(text: String, action: String?, f: () -> Unit) = Row(Modifier.fillMaxWidth().background(Raised).padding(start = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        Words(text, 14, Warn, m = Modifier.weight(1f).padding(vertical = 10.dp))
        if (action != null) Box(Modifier.heightIn(min = 48.dp).clickable(role = Role.Button, onClick = f).padding(horizontal = 16.dp), Alignment.Center) { Words(action, 14, bold = true) }
    }
    when {
        l is Link.Denied -> bar("The laptop no longer trusts this phone.", "Pair again") { hub.forget() }
        l is Link.Online || !slow -> {}
        down == null -> bar("Connecting to ${hub.laptop?.name}…", null) {}
        else -> {
            val why = remember(down) { hub.explain(down!!) }
            if (why.startsWith("Tailscale")) bar(why, "Open Tailscale") { hub.openTailscale() } else bar("$why Trying again.", "Now") { hub.retry() }
        }
    }
}

private val ROWS = listOf(
    listOf("Esc" to Key.ESC, "/" to null, "-" to null, "^C" to null, "Home" to Key.HOME, "↑" to Key.UP, "End" to Key.END, "PgUp" to Key.PGUP),
    listOf("Tab" to Key.TAB, "Ctrl" to null, "Alt" to null, "|" to null, "←" to Key.LEFT, "↓" to Key.DOWN, "→" to Key.RIGHT, "PgDn" to Key.PGDN),
)

@Composable private fun Keys(mods: Mods, send: (Key?, String?) -> Unit) = Column(Modifier.fillMaxWidth().background(Raised)) {
    val v = LocalView.current
    for (row in ROWS) Row(Modifier.fillMaxWidth()) {
        for ((label, k) in row) {
            val mod = when (label) { "Ctrl" -> mods.ctrl; "Alt" -> mods.alt; else -> null }
            fun act() = when { mod != null -> mod.tap(); label == "^C" -> send(null, "\u0003"); k != null -> send(k, null); else -> send(null, label) }
            val repeats = k != null && k != Key.ESC && k != Key.TAB
            Box(
                Modifier.weight(1f).height(46.dp).background(when (mod?.state) { 1 -> Faint; 2 -> Live; else -> Color.Transparent })
                    .semantics { role = Role.Button; contentDescription = label }
                    .pointerInput(label) {
                        coroutineScope {
                            awaitEachGesture {
                                awaitFirstDown()
                                v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                                act()
                                val hold: Job? = if (repeats) launch { delay(380); while (true) { act(); delay(45) } } else null
                                waitForUpOrCancellation()
                                hold?.cancel()
                            }
                        }
                    }, Alignment.Center,
            ) { BasicText(label, style = TextStyle(if (mod?.on == true) Ground else Paper, if (label.length == 1) 18.sp else 13.sp, fontFamily = Mono, textAlign = TextAlign.Center), maxLines = 1) }
        }
    }
}
