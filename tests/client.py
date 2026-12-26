"""A minimal phone, for testing the agent end to end. Uses the same pinning and signatures as the app."""
import base64, hashlib, json, os, socket, ssl, struct, urllib.parse
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec

b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()


class Refused(Exception):
    pass


class Conn:
    def __init__(self, host, port, fp, timeout=15):
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE  # replaced by the pin below
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        self.s = ctx.wrap_socket(socket.create_connection((host, port), timeout))
        if b64(hashlib.sha256(self.s.getpeercert(True)).digest()) != fp:
            raise Refused("wrong certificate")
        self.hello = self.json()

    def exact(self, n):
        b = bytearray()
        while len(b) < n:
            c = self.s.recv(n - len(b))
            if not c:
                raise EOFError
            b += c
        return bytes(b)

    def read(self):
        n, k = struct.unpack(">IB", self.exact(5))
        return k, self.exact(n - 1)

    def write(self, kind, data=b""):
        self.s.sendall(struct.pack(">IB", len(data) + 1, kind) + data)

    def json(self):
        while True:
            k, b = self.read()
            if k == 1:
                return json.loads(b)

    def send(self, v):
        self.write(1, json.dumps(v).encode())


class Phone:
    def __init__(self, link):
        q = {k: v[0] for k, v in urllib.parse.parse_qs(urllib.parse.urlparse(link).query).items()}
        self.host, self.port, self.fp, self.secret = q["h"].split(",")[0], int(q["p"]), q["f"], q["s"]
        self.key, self.id = ec.generate_private_key(ec.SECP256R1()), None

    def sign(self, nonce, chan, dev):
        m = f"remoterminator-auth-v1\n{nonce}\n{self.fp}\n{chan}\n{dev}".encode()
        return b64(self.key.sign(m, ec.ECDSA(hashes.SHA256())))

    def pair(self, secret=None):
        secret = secret or self.secret
        c = Conn(self.host, self.port, self.fp)
        pub = self.key.public_key().public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
        c.send({"t": "pair", "secret": secret, "key": b64(pub), "name": "Test phone", "sig": self.sign(c.hello["nonce"], "pair", secret)})
        r = c.json()
        if r["t"] != "ok":
            raise Refused(r["message"])
        self.id = r["device"]

    def open(self, chan, **kw):
        c = Conn(self.host, self.port, self.fp)
        c.send({"t": "auth", "device": self.id, "chan": chan, "sig": self.sign(c.hello["nonce"], chan, self.id), **kw})
        c.ok = c.json()
        if c.ok["t"] != "ok":
            raise Refused(c.ok["code"] + ": " + c.ok["message"])
        return c


class Control:
    def __init__(self, phone):
        self.c, self.n, self.events = phone.open("control"), 0, []

    def __call__(self, op, **kw):
        self.n += 1
        self.c.send({"id": self.n, "op": op, **kw})
        while True:
            v = self.c.json()
            if v.get("id") == self.n:
                if not v["ok"]:
                    raise Refused(v["e"])
                return v.get("r")
            self.events.append(v)

    def event(self, match):
        while True:
            for i, e in enumerate(self.events):
                if match(e):
                    return self.events.pop(i)
            self.events.append(self.c.json())
