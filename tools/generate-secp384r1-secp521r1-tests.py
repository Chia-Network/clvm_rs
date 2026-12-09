from pathlib import Path
from ecdsa import SigningKey, NIST384p, NIST521p
from hashlib import sha256
from random import randbytes, randint, seed, sample


def flip_bit(b: bytes) -> bytearray:
    idx = randint(0, len(b) - 1)
    bit = 1 << randint(0, 7)
    ret = bytearray(b)
    ret[idx] ^= bit
    return ret


def keep(x):
    return x


class Curve:
    def __init__(self, name: str, curve, cost: int):
        self.name = name
        self.curve = curve
        self.cost = cost
        self.order = curve.order
        self.size = curve.baselen
        self.keys = [
            SigningKey.from_secret_exponent(randint(1, self.order - 1), curve=curve, hashfunc=sha256)
            for _ in range(SIZE)
        ]

    def sign(self, sk: SigningKey) -> tuple[bytes, bytes]:
        msg = randbytes(randint(3, 40))
        digest = sha256(msg).digest()
        return digest, sk.sign_digest_deterministic(digest, hashfunc=sha256)

    def int_bytes(self, v: int) -> bytes:
        return v.to_bytes(self.size, "big")

    def line(self, f, pk: bytes, digest: bytes, sig: bytes, expect: str) -> None:
        f.write(f"{self.name} 0x{bytes(pk).hex()} 0x{bytes(digest).hex()} 0x{bytes(sig).hex()} => {expect}")
        if expect != "FAIL":
            f.write(f" | {self.cost}")
        f.write("\n")

    def cases(self, f, num, encoding, filter_pk, filter_msg, filter_sig, expect: str) -> None:
        for sk in sample(self.keys, num):
            digest, sig = self.sign(sk)
            pk = sk.verifying_key.to_string(encoding)
            self.line(f, filter_pk(pk), filter_msg(digest), filter_sig(sig), expect)

    def write(self, f) -> None:
        f.write(f"; valid signatures, compressed keys\n")
        self.cases(f, SIZE, "compressed", keep, keep, keep, "0")

        f.write(f"\n; valid signatures, uncompressed keys\n")
        self.cases(f, 5, "uncompressed", keep, keep, keep, "0")

        f.write(f"\n; the twin of a valid signature, with n - s in place of s, is also valid\n")
        for sk in sample(self.keys, 3):
            digest, sig = self.sign(sk)
            r, s = sig[: self.size], int.from_bytes(sig[self.size :], "big")
            twin = r + self.int_bytes(self.order - s)
            self.line(f, sk.verifying_key.to_string("compressed"), digest, twin, "0")

        f.write(f"\n; a changed bit in the key, the digest or the signature\n")
        self.cases(f, 3, "compressed", flip_bit, keep, keep, "FAIL")
        self.cases(f, 3, "compressed", keep, flip_bit, keep, "FAIL")
        self.cases(f, 3, "compressed", keep, keep, flip_bit, "FAIL")

        sk = self.keys[0]
        digest, sig = self.sign(sk)
        compressed = sk.verifying_key.to_string("compressed")
        uncompressed = sk.verifying_key.to_string("uncompressed")
        r, s = sig[: self.size], sig[self.size :]

        f.write(f"\n; the key and signature that the cases below change\n")
        self.line(f, compressed, digest, sig, "0")

        f.write(f"\n; r or s out of range\n")
        zero, n = self.int_bytes(0), self.int_bytes(self.order)
        for bad in (zero + s, r + zero, n + s, r + n):
            self.line(f, compressed, digest, bad, "FAIL")

        f.write(f"\n; a point that isn't on the curve, the point at infinity, and tags that aren't accepted\n")
        y = int.from_bytes(uncompressed[1 + self.size :], "big")
        off_curve = uncompressed[: 1 + self.size] + self.int_bytes((y + 1) % self.curve.curve.p())
        self.line(f, off_curve, digest, sig, "FAIL")
        self.line(f, b"\x00", digest, sig, "FAIL")
        for tag in (0x00, 0x01, 0x06, 0x07):
            self.line(f, bytes([tag]) + compressed[1:], digest, sig, "FAIL")
        self.line(f, b"\x02" + uncompressed[1:], digest, sig, "FAIL")
        self.line(f, b"\x04" + compressed[1:], digest, sig, "FAIL")

        f.write(f"\n; arguments one byte too short and one byte too long\n")
        self.line(f, compressed[:-1], digest, sig, "FAIL")
        self.line(f, compressed + b"\x00", digest, sig, "FAIL")
        self.line(f, compressed, digest[:-1], sig, "FAIL")
        self.line(f, compressed, digest + b"\x00", sig, "FAIL")
        self.line(f, compressed, digest, sig[:-1], "FAIL")
        self.line(f, compressed, digest, sig + b"\x00", "FAIL")
        self.line(f, compressed, digest, b"\x00" + sig, "FAIL")

        f.write(f"\n; a digest of another size than 32 bytes\n")
        sig48 = sk.sign_digest_deterministic(randbytes(48), hashfunc=sha256, allow_truncate=True)
        self.line(f, compressed, randbytes(48), sig48, "FAIL")

        f.write(f"\n; missing, extra and invalid arguments\n")
        f.write(f"{self.name} 0x{compressed.hex()} 0x{digest.hex()} => FAIL\n")
        f.write(f"{self.name} 0x{compressed.hex()} => FAIL\n")
        f.write(f"{self.name} => FAIL\n")
        f.write(f"{self.name} 0x{compressed.hex()} 0x{digest.hex()} 0x{sig.hex()} 0x00 => FAIL\n")
        f.write(f"{self.name} 0x{compressed.hex()} 0x{digest.hex()} (0 1 2) => FAIL\n")
        f.write(f"{self.name} 0x{compressed.hex()} (0 1 2) 0x{sig.hex()} => FAIL\n")
        f.write(f"{self.name} (0 1 2) 0x{digest.hex()} 0x{sig.hex()} => FAIL\n")


seed(1337)

SIZE = 30

for name, curve, cost in (
    ("secp384r1_verify", NIST384p, 10000000),
    ("secp521r1_verify", NIST521p, 9000000),
):
    c = Curve(name, curve, cost)
    short = name.split("_")[0]
    p = Path(__file__).parent.parent / f"op-tests/test-{short}.txt"
    with open(p, "w+") as f:
        f.write("; This file was generated by tools/generate-secp384r1-secp521r1-tests.py\n\n")
        c.write(f)
