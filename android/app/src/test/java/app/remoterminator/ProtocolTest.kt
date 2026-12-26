package app.remoterminator

import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.security.KeyPairGenerator
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec

class TestSigner : Signer {
    private val k = KeyPairGenerator.getInstance("EC").apply { initialize(ECGenParameterSpec("secp256r1")) }.generateKeyPair()
    override val publicKey = point(k.public as ECPublicKey)
    override fun sign(message: ByteArray): ByteArray = Signature.getInstance("SHA256withECDSA").run { initSign(k.private); update(message); sign() }
}

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = android.app.Application::class)
class ProtocolTest {
    @Test fun keysMatchARealTerminal() {
        assertEquals("\u001b[A", Encode.key(Key.UP, false, false, false, false))
        assertEquals("\u001bOA", Encode.key(Key.UP, false, false, false, true))
        assertEquals("\u001b[1;5C", Encode.key(Key.RIGHT, true, false, false, true))
        assertEquals("\u001b[<64;5;10M", Encode.wheel(true, 4, 9, 1))
        assertEquals("\u001b[Ma%*", Encode.wheel(false, 4, 9, 2))
        assertTrue(Encode.wheel(true, 300, 150, 2).all { it.code < 128 })
        assertEquals("\u0003", Encode.text("c", true, false))
        assertEquals("\u0003", Encode.text("C", true, false))
        assertEquals("\u001bb", Encode.text("b", false, true))
        assertEquals("ls\r", Encode.text("ls\n", false, false))
    }

    /** Needs a running agent; tests/app.sh provides one and its pairing link. */
    @Test fun pairsAndUsesARealShell() {
        val link = System.getenv("RT_LINK").orEmpty()
        assumeTrue(link.isNotEmpty())
        val me = TestSigner()
        try { Conn.pair(link.replace(Regex("&f=[^&]+"), "&f=" + "A".repeat(43)), me, "x"); fail("accepted a wrong laptop") } catch (_: WrongLaptop) {}
        val laptop = Laptop.load(Conn.pair(link, me, "App test").save())
        try { Conn.pair(link, me, "again"); fail("code worked twice") } catch (e: Refused) { assertEquals("pairing", e.code) }

        val screen = java.util.concurrent.atomic.AtomicReference(Screen.EMPTY)
        var id = 0L
        val states = java.util.Collections.synchronizedList(mutableListOf<Link>())
        fun until(what: String, f: () -> Boolean) { val end = System.currentTimeMillis() + 10000; while (!f()) { if (System.currentTimeMillis() > end) fail("$what\n${screen.get().text()}\n$states"); Thread.sleep(20) } }
        fun link(term: Long?) = TermLink(laptop, me, term, { states += it }, { screen.set(it) }, { id = it }).start()

        var t = link(null)
        t.resize(50, 20)
        until("connects") { states.lastOrNull() is Link.Online }
        t.input("PS1='> '\r") // a long prompt would wrap the words looked for below
        t.input("echo \$((6*7))-ok\r")
        until("runs a command") { "42-ok" in screen.get().text() }
        t.resize(70, 25); t.input("stty size\r")
        until("follows the phone's size") { "25 70" in screen.get().text() }
        t.input("vi -u NONE\r"); until("full-screen programs") { screen.get().alt }
        t.input("\u001b:q!\r"); until("leaves them") { !screen.get().alt }
        t.input("sleep 50\r"); until("sleep") { "sleep 50" in screen.get().text() }
        t.stop()
        val first = id
        screen.set(Screen.EMPTY)
        t = link(first); t.resize(70, 25)
        until("comes back to the same shell") { "sleep 50" in screen.get().text() && id == first }
        t.input(Encode.text("c", true, false)); t.paste("echo pasted"); until("paste") { "echo pasted" in screen.get().text() }
        t.input("\r")
        val list = Conn.ask(laptop, me, "term.list") as org.json.JSONArray
        assertTrue((0 until list.length()).any { list.getJSONObject(it).getLong("id") == first })
        Conn.ask(laptop, me, "term.close", org.json.JSONObject().put("term", first))
        t.stop()
        t = link(first); t.resize(40, 20)
        until("a vanished shell is replaced") { id != first && states.last() is Link.Online }
        t.stop()
        Conn.ask(laptop, me, "device.revoke", org.json.JSONObject().put("device", laptop.device))
        states.clear(); t = link(id); t.resize(40, 20)
        until("revocation is final") { states.lastOrNull() is Link.Denied }
    }
}
