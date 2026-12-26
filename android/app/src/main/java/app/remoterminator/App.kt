package app.remoterminator

import android.app.Application
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.NetworkInterface
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.PrivateKey
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.util.concurrent.Executors

fun point(k: ECPublicKey): ByteArray {
    fun fixed(b: ByteArray) = ByteArray(32).also { o -> val s = b.dropWhile { it == 0.toByte() }; s.forEachIndexed { i, x -> o[32 - s.size + i] = x } }
    return byteArrayOf(4) + fixed(k.w.affineX.toByteArray()) + fixed(k.w.affineY.toByteArray())
}

/** The key is created in the phone's secure hardware and cannot be copied out of it. */
class KeystoreSigner : Signer {
    private val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    init {
        if (!store.containsAlias(ALIAS)) KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, "AndroidKeyStore").run {
            initialize(KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_SIGN).setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1")).setDigests(KeyProperties.DIGEST_SHA256).build())
            generateKeyPair()
        }
    }
    override val publicKey get() = point(store.getCertificate(ALIAS).publicKey as ECPublicKey)
    override fun sign(message: ByteArray): ByteArray = Signature.getInstance("SHA256withECDSA").run { initSign(store.getKey(ALIAS, null) as PrivateKey); update(message); sign() }
    companion object { const val ALIAS = "remoterminator" }
}

/** A title without the spinner or counter some programs animate in it. */
fun steady(title: String) = title.filter { it.isLetter() }

class Shell(val id: Long, val title: String)

class App : Application() {
    lateinit var hub: Hub
    override fun onCreate() {
        super.onCreate()
        hub = Hub(this)
    }
}

/** Everything the screens show, and everything they can do. */
class Hub(private val ctx: Context, makeSigner: () -> Signer = ::KeystoreSigner) {
    private val prefs = ctx.getSharedPreferences("remoterminator", Context.MODE_PRIVATE)
    private val main = Handler(Looper.getMainLooper())
    private val work = Executors.newCachedThreadPool()
    private val signer by lazy(makeSigner)
    private val net = ctx.getSystemService(ConnectivityManager::class.java)

    var laptop by mutableStateOf(prefs.getString("laptop", null)?.let { runCatching { Laptop.load(it) }.getOrNull() }); private set
    var link by mutableStateOf<Link>(Link.Connecting); private set
    var screen by mutableStateOf(Screen.EMPTY); private set
    var current by mutableStateOf<Long?>(null); private set
    val shells = mutableStateListOf<Shell>()
    var problem by mutableStateOf<String?>(null)
    var pairing by mutableStateOf(false); private set
    var fontSp by mutableStateOf(prefs.getFloat("font", 12f)); private set

    private var term: TermLink? = null
    private var size: Pair<Int, Int>? = null
    private var visible = false
    private var waiting = false
    private var refreshed = 0L
    internal var refreshes = 0; private set

    init {
        net.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(n: Network) { main.post { term?.kick() } }
        })
    }

    fun tailscaleOn() = runCatching {
        NetworkInterface.getNetworkInterfaces().asSequence().filter { it.isUp }.flatMap { it.inetAddresses.asSequence() }
            .any { it is Inet4Address && it.address[0].toInt() and 0xff == 100 && it.address[1].toInt() and 0xc0 == 64 } && hasVpn()
    }.getOrDefault(false)
    // Some carriers hand out 100.64.x.x addresses themselves, so the address alone proves nothing.
    @Suppress("DEPRECATION") private fun hasVpn() = net.allNetworks.any { net.getNetworkCapabilities(it)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true }

    fun openTailscale() {
        val i = ctx.packageManager.getLaunchIntentForPackage(TAILSCALE) ?: Intent(Intent.ACTION_VIEW, Uri.parse("https://play.google.com/store/apps/details?id=$TAILSCALE"))
        runCatching { ctx.startActivity(i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }.onFailure { problem = "Install the Tailscale app, then come back here." }
    }

    fun explain(e: Exception): String = when {
        e is Refused -> e.message ?: "The laptop refused"
        e is WrongLaptop -> "A different computer answered at your laptop's address. If you reinstalled the agent, forget this laptop and pair again."
        net.activeNetwork == null -> "This phone has no internet connection."
        !tailscaleOn() -> "Tailscale is off on this phone."
        e.message?.contains("refused", true) == true -> "The laptop is on, but Remoterminator is not running on it."
        else -> "The laptop is not answering. It may be asleep, switched off or offline."
    }

    fun pair(code: String) {
        if (pairing) return
        pairing = true; problem = null
        work.execute {
            val r = runCatching { Conn.pair(code, signer, Settings.Global.getString(ctx.contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL) }
            main.post {
                pairing = false
                r.onSuccess { l -> prefs.edit().putString("laptop", l.save()).remove("term").apply(); laptop = l; open(null) }
                    .onFailure { problem = explain(it as? Exception ?: Exception(it)) }
            }
        }
    }

    /** Forget locally, and ask the laptop to stop trusting this phone if it can be reached. */
    fun forget() {
        val l = laptop ?: return
        work.execute { runCatching { Conn.ask(l, signer, "device.revoke", JSONObject().put("device", l.device)) } }
        term?.stop(); term = null
        prefs.edit().remove("laptop").remove("term").apply()
        laptop = null; shells.clear(); screen = Screen.EMPTY; current = null; problem = null
    }

    fun onShow() {
        visible = true
        if (laptop != null && term == null) open(prefs.getLong("term", 0).takeIf { it != 0L })
    }
    /** Shells keep running on the laptop, so holding a connection from the background would only cost battery. */
    fun onHide() { visible = false; term?.stop(); term = null }

    /** Null starts a new shell. */
    fun open(id: Long?) {
        val l = laptop ?: return
        term?.stop()
        if (id != current) screen = Screen.EMPTY
        current = id
        link = Link.Connecting
        if (!visible) { term = null; return }
        var mine: TermLink? = null
        fun ui(f: () -> Unit) { main.post { if (term === mine) f() } }
        val t = TermLink(l, signer, id,
            onLink = { s -> ui { link = s; if (s is Link.Online) refresh() } },
            onScreen = { s -> ui {
                val ended = s.exit != screen.exit
                val renamed = steady(s.title) != steady(screen.title)
                screen = s
                if (ended) refresh() else if (renamed) refreshSoon()
            } },
            onTerm = { n -> ui { current = n; prefs.edit().putLong("term", n).apply() } })
        mine = t; term = t
        size?.let { t.resize(it.first, it.second) }
        t.start()
    }
    fun close(id: Long) {
        val l = laptop ?: return
        work.execute {
            val r = runCatching { Conn.ask(l, signer, "term.close", JSONObject().put("term", id)) }
            main.post {
                if (r.isSuccess) {
                    shells.removeAll { it.id == id }
                    if (id == current) open(shells.lastOrNull()?.id)
                }
                refresh()
            }
        }
    }
    /** Each refresh is a connection of its own, so a program that keeps renaming itself gets one every ten seconds at most. */
    private fun refreshSoon() {
        if (waiting) return
        waiting = true
        main.postDelayed({ waiting = false; if (visible) refresh() }, (refreshed + 10_000 - SystemClock.uptimeMillis()).coerceAtLeast(300))
    }
    private fun refresh() {
        val l = laptop ?: return
        refreshed = SystemClock.uptimeMillis()
        refreshes++
        work.execute {
            val a = runCatching { Conn.ask(l, signer, "term.list") as JSONArray }.getOrNull() ?: return@execute
            val v = List(a.length()) { a.getJSONObject(it).run { Shell(getLong("id"), optString("running").ifEmpty { optString("title") }) } }
            main.post { shells.clear(); shells.addAll(v) }
        }
    }

    fun retry() { term?.kick() }
    fun input(s: String) { if (link is Link.Online) term?.input(s) }
    fun paste(s: String) { if (link is Link.Online) term?.paste(s) }
    fun view(back: Int) { term?.view(back) }
    fun resize(cols: Int, rows: Int) { size = cols to rows; term?.resize(cols, rows) }
    fun font(sp: Float) { fontSp = sp.coerceIn(6f, 28f); prefs.edit().putFloat("font", fontSp).apply() }

    companion object { const val TAILSCALE = "com.tailscale.ipn" }
}
