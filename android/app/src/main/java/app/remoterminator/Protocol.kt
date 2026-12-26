package app.remoterminator

import org.json.JSONArray
import org.json.JSONObject
import java.io.DataInputStream
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import java.net.URLDecoder
import java.security.MessageDigest
import java.security.SecureRandom
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.Base64
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket
import javax.net.ssl.X509TrustManager

/** This phone's identity. The private key stays inside whatever implements this. */
interface Signer {
    /** Uncompressed P-256 point. */
    val publicKey: ByteArray
    fun sign(message: ByteArray): ByteArray
}

data class Laptop(val name: String, val hosts: List<String>, val port: Int, val fingerprint: String, val device: String) {
    fun save(): String = JSONObject().put("name", name).put("hosts", JSONArray(hosts)).put("port", port).put("fp", fingerprint).put("device", device).toString()
    companion object {
        fun load(s: String) = JSONObject(s).run {
            val h = getJSONArray("hosts")
            Laptop(getString("name"), List(h.length()) { h.getString(it) }, getInt("port"), getString("fp"), getString("device"))
        }
    }
}

/** The laptop answered and said no. */
class Refused(val code: String, message: String) : Exception(message)
class WrongLaptop : IOException("The computer at this address is not the one you paired with")

private val b64 = Base64.getUrlEncoder().withoutPadding()
fun ByteArray.b64url(): String = b64.encodeToString(this)

/** Trusts exactly one certificate: the one from the pairing code. */
private class Pin(val fingerprint: String) : X509TrustManager {
    override fun checkServerTrusted(chain: Array<X509Certificate>, type: String?) {
        val got = MessageDigest.getInstance("SHA-256").digest(chain[0].encoded).b64url()
        if (!MessageDigest.isEqual(got.toByteArray(), fingerprint.toByteArray())) throw CertificateException("pin")
    }
    override fun checkClientTrusted(chain: Array<X509Certificate>, type: String?) = throw CertificateException()
    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
}

class Conn private constructor(private val s: SSLSocket) {
    private val input = DataInputStream(s.inputStream.buffered(32768))
    lateinit var ok: JSONObject; private set

    class Frame(val kind: Int, val data: ByteArray) {
        fun json() = JSONObject(String(data))
    }

    /** Null when nothing began to arrive within [patience]; a frame that has begun is always finished. */
    fun read(patience: Int): Frame? {
        s.soTimeout = patience
        val first = try { input.read() } catch (e: SocketTimeoutException) { return null }
        if (first < 0) throw IOException("closed")
        s.soTimeout = 15000
        val n = first shl 24 or (input.readUnsignedByte() shl 16) or (input.readUnsignedByte() shl 8) or input.readUnsignedByte()
        if (n < 1 || n > MAX) throw IOException("bad frame")
        val kind = input.readUnsignedByte()
        return Frame(kind, ByteArray(n - 1).also(input::readFully))
    }
    @Synchronized fun write(kind: Int, data: ByteArray) {
        val n = data.size + 1
        val b = ByteArray(n + 4)
        for (i in 0..3) b[i] = (n ushr (24 - 8 * i)).toByte()
        b[4] = kind.toByte()
        data.copyInto(b, 5)
        s.outputStream.write(b)
        s.outputStream.flush()
    }
    fun send(v: JSONObject) = write(JSON, v.toString().toByteArray())
    fun close() { runCatching { s.close() } }
    private fun reply() = (read(15000) ?: throw SocketTimeoutException()).json()

    companion object {
        const val JSON = 1
        const val TERM_INPUT = 0x31
        const val MAX = 4 shl 20

        private fun dial(hosts: List<String>, port: Int, fp: String): Conn {
            var last: IOException = IOException("no address")
            for (h in hosts) {
                val raw = Socket()
                try {
                    raw.tcpNoDelay = true
                    raw.connect(InetSocketAddress(h, port), 7000)
                    raw.soTimeout = 12000
                    val ctx = SSLContext.getInstance("TLSv1.3").apply { init(null, arrayOf(Pin(fp)), SecureRandom()) }
                    val s = ctx.socketFactory.createSocket(raw, h, port, true) as SSLSocket
                    s.enabledProtocols = arrayOf("TLSv1.3")
                    s.startHandshake()
                    return Conn(s)
                } catch (e: IOException) {
                    runCatching { raw.close() }
                    if (generateSequence<Throwable>(e) { it.cause }.any { it is CertificateException }) throw WrongLaptop()
                    // "Refused" says more than a later timeout on another address: the machine is up.
                    if (last !is java.net.ConnectException || last.message?.contains("refused", true) != true) last = e
                }
            }
            throw last
        }
        private fun message(nonce: String, fp: String, chan: String, device: String) = "remoterminator-auth-v1\n$nonce\n$fp\n$chan\n$device".toByteArray()
        private fun check(v: JSONObject): JSONObject {
            if (v.optString("t") != "ok") throw Refused(v.optString("code"), v.optString("message", "Refused"))
            return v
        }
        private inline fun <T> guard(c: Conn, f: () -> T): T = try { f() } catch (e: Throwable) { c.close(); throw e }

        fun open(l: Laptop, k: Signer, chan: String, args: JSONObject = JSONObject()): Conn {
            val c = dial(l.hosts, l.port, l.fingerprint)
            return guard(c) {
                val nonce = c.reply().getString("nonce")
                c.send(args.put("t", "auth").put("device", l.device).put("chan", chan).put("sig", k.sign(message(nonce, l.fingerprint, chan, l.device)).b64url()))
                c.ok = check(c.reply())
                c
            }
        }

        /** [link] is what `remoterminator pair` shows. */
        fun pair(link: String, k: Signer, phone: String): Laptop {
            val q = link.trim().substringAfter("remoterminator://pair?", "").split('&').filter { '=' in it }
                .associate { it.substringBefore('=') to URLDecoder.decode(it.substringAfter('='), "UTF-8") }
            val hosts = q["h"]?.split(',')?.filter { it.isNotBlank() }
            val (port, fp, secret) = Triple(q["p"]?.toIntOrNull(), q["f"], q["s"])
            if (hosts.isNullOrEmpty() || port == null || fp?.length != 43 || secret.isNullOrEmpty()) throw Refused("link", "That is not a Remoterminator pairing code")
            val c = dial(hosts, port, fp)
            return guard(c) {
                val nonce = c.reply().getString("nonce")
                c.send(JSONObject().put("t", "pair").put("secret", secret).put("key", k.publicKey.b64url()).put("name", phone).put("sig", k.sign(message(nonce, fp, "pair", secret)).b64url()))
                val r = check(c.reply())
                c.close()
                Laptop(r.optString("name", q["n"] ?: "Laptop"), hosts, port, fp, r.getString("device"))
            }
        }

        /** One question on the control channel. */
        fun ask(l: Laptop, k: Signer, op: String, args: JSONObject = JSONObject()): Any? {
            val c = open(l, k, "control")
            return guard(c) {
                c.send(args.put("id", 1).put("op", op))
                var v: JSONObject
                do v = c.reply() while (v.optInt("id") != 1)
                c.close()
                if (!v.getBoolean("ok")) throw Refused("failed", v.optString("e"))
                v.opt("r")
            }
        }
    }
}
