from __future__ import annotations

import json
from collections.abc import Callable
from hashlib import sha256, sha384, sha512
from pathlib import Path
from random import randbytes, randint, seed
from typing import TYPE_CHECKING, Literal, TextIO, TypedDict
from urllib.request import urlopen

from ecdsa import BadSignatureError, MalformedPointError, SigningKey, VerifyingKey, NIST384p, NIST521p, der
from ecdsa.curves import Curve
from ecdsa.keys import oid_ecPublicKey

if TYPE_CHECKING:
    from hashlib import _Hash


class WycheproofCase(TypedDict):
    tcId: int
    public: str
    private: str
    shared: str
    result: Literal["valid", "invalid", "acceptable"]
    comment: str


class WycheproofGroup(TypedDict):
    curve: str
    encoding: str
    tests: list[WycheproofCase]


class WycheproofVectors(TypedDict):
    numberOfTests: int
    testGroups: list[WycheproofGroup]


WYCHEPROOF_REV = "c0cfeee0654850a5f407628a00381e6e685227cd"
WYCHEPROOF_SHA256 = {
    "secp384r1": "25a9c41573dbea97c5b4be2dd00369fa68dc37ac8f41807d8e16226d188ec6a7",
    "secp521r1": "b5e379919833afa94ef6cb7e085367408a5ea63cf486ad008ad36ef9be4bebf0",
}


def download_wycheproof(curve_name: str) -> WycheproofVectors:
    filename = f"ecdh_{curve_name}_test.json"
    url = f"https://raw.githubusercontent.com/C2SP/wycheproof/{WYCHEPROOF_REV}/testvectors_v1/{filename}"
    with urlopen(url, timeout=30) as response:
        data = response.read()
    if sha256(data).hexdigest() != WYCHEPROOF_SHA256[curve_name]:
        raise ValueError(f"SHA-256 mismatch for {url}")
    vectors: WycheproofVectors = json.loads(data)
    return vectors


def flip_bit(b: bytes) -> bytes:
    ret = bytearray(b)
    ret[randint(0, len(b) - 1)] ^= 1 << randint(0, 7)
    return bytes(ret)


def wycheproof_sec1(public: bytes, curve: Curve) -> bytes | None:
    """Extract the bit string only from a canonical SPKI for the operator's curve."""
    try:
        body, _ = der.remove_sequence(public)
        _, bits = der.remove_sequence(body)
        point, _ = der.remove_bitstring(bits, 0)
    except der.UnexpectedDER:
        return None
    algorithm = der.encode_sequence(der.encode_oid(*oid_ecPublicKey), curve.encoded_oid)
    if public == der.encode_sequence(algorithm, der.encode_bitstring(point, 0)):
        return point
    return None


def write_wycheproof_tests(
    f: TextIO, curve: Curve, line: Callable[[bytes, bytes, bytes, bool], None], vectors: WycheproofVectors
) -> None:
    filename = f"ecdh_{curve.openssl_name}_test.json"
    digest = bytes(32)
    f.write(f"\n; Adapted ECDH vectors from Wycheproof {filename}\n")
    seen = set()
    for group in vectors["testGroups"]:
        assert group["curve"] == curve.openssl_name and group["encoding"] == "asn"
        for test in group["tests"]:
            case = test["tcId"]
            assert case not in seen
            seen.add(case)
            public = bytes.fromhex(test["public"])
            point = wycheproof_sec1(public, curve)
            d = int(test["private"], 16)
            # With a zero digest, ECDSA checks x((r/s) Q) mod n == r.
            # Set r from the shared x coordinate and r/s = d, so verification
            # exercises the vector's scalar multiplication on its peer key Q.
            # Cases without a shared secret still get in-range signature scalars.
            r = int(test["shared"] or "1", 16) % curve.order
            if r == 0:
                # ECDSA disallows r=0. Check the original shared x, then use 2d Q.
                assert point is not None
                key = VerifyingKey.from_string(point, curve=curve)
                shared_point = key.pubkey.point * d
                assert shared_point.x() == int(test["shared"], 16)
                r = shared_point.double().x() % curve.order
                d *= 2
            s = r * pow(d, -1, curve.order) % curve.order
            sig = r.to_bytes(curve.baselen, "big") + s.to_bytes(curve.baselen, "big")

            if point is None:
                # CLVM takes raw SEC1 points. For a malformed or foreign-curve
                # envelope, exercise rejection of the original encoded input.
                f.write(f"; tcId {case}: encoded key rejection ({test['comment']})\n")
                assert test["result"] != "valid"
                line(public, digest, sig, False)
            else:
                # An ECDH "acceptable" result leaves encoding policy open.
                # Check the actual SEC1 input and derived signature independently.
                try:
                    key = VerifyingKey.from_string(point, curve=curve, valid_encodings={"compressed", "uncompressed"})
                    valid = key.verify_digest(sig, digest)
                except (MalformedPointError, BadSignatureError):
                    valid = False
                if test["result"] != "acceptable":
                    assert valid == (test["result"] == "valid"), (filename, case)
                f.write(f"; tcId {case}: SEC1 point ({test['comment']})\n")
                line(point, digest, sig, valid)
    assert len(seen) == vectors["numberOfTests"]


def write_tests(
    f: TextIO,
    name: str,
    curve: Curve,
    cost: int,
    padded_hash: Callable[[], _Hash],
    pad: int,
    vectors: WycheproofVectors,
) -> None:
    size = curve.baselen

    def line(pk: bytes, digest: bytes, sig: bytes, valid: bool) -> None:
        expect = f"0 | {cost}" if valid else "FAIL"
        f.write(f"{name} 0x{pk.hex()} 0x{digest.hex()} 0x{sig.hex()} => {expect}\n")

    def new_case() -> tuple[SigningKey, bytes, bytes]:
        sk = SigningKey.from_secret_exponent(randint(1, curve.order - 1), curve=curve)
        digest = sha256(randbytes(randint(3, 40))).digest()
        return sk, digest, sk.sign_digest_deterministic(digest, hashfunc=sha256)

    f.write("; valid signatures, compressed and uncompressed keys\n")
    for encoding in ["compressed"] * 10 + ["uncompressed"] * 5:
        sk, digest, sig = new_case()
        line(sk.verifying_key.to_string(encoding), digest, sig, True)

    f.write("\n; the twin with n - s in place of s is also valid\n")
    for _ in range(2):
        sk, digest, sig = new_case()
        twin_s = curve.order - int.from_bytes(sig[size:], "big")
        line(sk.verifying_key.to_string("compressed"), digest, sig[:size] + twin_s.to_bytes(size, "big"), True)

    f.write("\n; compact keys (0x05 and x) decode to the point with the smaller of y and p - y,\n")
    f.write("; so they verify only for keys whose y is the smaller one\n")
    small, large = 0, 0
    while small < 2 or large < 1:
        sk, digest, sig = new_case()
        full = sk.verifying_key.to_string("uncompressed")
        y = int.from_bytes(full[1 + size :], "big")
        is_small = y < curve.curve.p() - y
        wanted = small < 2 if is_small else large < 1
        if wanted:
            line(b"\x05" + full[1 : 1 + size], digest, sig, is_small)
            small, large = small + is_small, large + (not is_small)

    f.write(
        f"\n; Sign the 32-byte digest as a prehash with {pad} leading zero bytes. "
        f"Use {padded_hash().name} for RFC 6979 nonce generation. Verify against the original 32-byte digest.\n"
    )
    for _ in range(2):
        sk, digest, _ = new_case()
        sig = sk.sign_digest_deterministic(b"\x00" * pad + digest, hashfunc=padded_hash)
        line(sk.verifying_key.to_string("compressed"), digest, sig, True)

    f.write("\n; a changed bit in the key, the digest or the signature\n")
    for i in range(3):
        sk, digest, sig = new_case()
        args = [sk.verifying_key.to_string("compressed"), digest, sig]
        args[i] = flip_bit(args[i])
        line(args[0], args[1], args[2], False)

    sk, digest, sig = new_case()
    pk = sk.verifying_key.to_string("compressed")
    full = sk.verifying_key.to_string("uncompressed")
    r, s = sig[:size], sig[size:]
    zero, n = bytes(size), curve.order.to_bytes(size, "big")

    f.write("\n; r or s equal to 0 or n\n")
    for bad in (zero + s, r + zero, n + s, r + n):
        line(pk, digest, bad, False)

    f.write("\n; a point off the curve and the point at infinity\n")
    y = int.from_bytes(full[1 + size :], "big")
    line(full[: 1 + size] + ((y + 1) % curve.curve.p()).to_bytes(size, "big"), digest, sig, False)
    line(b"\x00", digest, sig, False)

    # G and -G share x and have opposite y parity. Use a matching key for
    # each parity tag so a hybrid key cannot fail just because of its parity.
    f.write("\n; every key tag with x alone and with both coordinates\n")
    tag_keys = {}
    for scalar in (1, curve.order - 1):
        key = SigningKey.from_secret_exponent(scalar, curve=curve)
        point = key.verifying_key.to_string("uncompressed")[1:]
        y = int.from_bytes(point[size:], "big")
        tag_keys[y % 2] = point, key.sign_digest_deterministic(digest, hashfunc=sha256)
        if y < curve.curve.p() - y:
            compact_parity = y % 2
    for tag in range(256):
        point, signature = tag_keys[compact_parity if tag == 0x05 else tag % 2]
        prefix = bytes([tag])
        line(prefix + point[:size], digest, signature, tag in (0x02, 0x03, 0x05))
        line(prefix + point, digest, signature, tag == 0x04)

    f.write("\n; each argument one byte short and one byte long\n")
    line(pk[:-1], digest, sig, False)
    line(pk + b"\x00", digest, sig, False)
    line(pk, digest[:-1], sig, False)
    line(pk, digest + b"\x00", sig, False)
    line(pk, digest, sig[:-1], False)
    line(pk, digest, sig + b"\x00", False)

    f.write("\n; the padded digest itself is rejected: only 32 bytes are accepted\n")
    padded = sk.sign_digest_deterministic(b"\x00" * pad + digest, hashfunc=padded_hash)
    line(pk, b"\x00" * pad + digest, padded, False)

    f.write("\n; missing, extra and pair arguments\n")
    f.write(f"{name} 0x{pk.hex()} 0x{digest.hex()} => FAIL\n")
    f.write(f"{name} 0x{pk.hex()} => FAIL\n")
    f.write(f"{name} => FAIL\n")
    f.write(f"{name} 0x{pk.hex()} 0x{digest.hex()} 0x{sig.hex()} 0x00 => FAIL\n")
    f.write(f"{name} (0 1 2) 0x{digest.hex()} 0x{sig.hex()} => FAIL\n")
    f.write(f"{name} 0x{pk.hex()} (0 1 2) 0x{sig.hex()} => FAIL\n")
    f.write(f"{name} 0x{pk.hex()} 0x{digest.hex()} (0 1 2) => FAIL\n")

    write_wycheproof_tests(f, curve, line, vectors)


seed(1337)
wycheproof = {name: download_wycheproof(name) for name in WYCHEPROOF_SHA256}

for curve_name, curve, cost, padded_hash, pad in (
    ("secp384r1", NIST384p, 9000000, sha384, 16),
    ("secp521r1", NIST521p, 9000000, sha512, 32),
):
    p = Path(__file__).parent.parent / f"op-tests/test-{curve_name}.txt"
    with open(p, "w") as f:
        f.write("; This file was generated by tools/generate-secp384r1-secp521r1-tests.py\n\n")
        write_tests(f, f"{curve_name}_verify", curve, cost, padded_hash, pad, wycheproof[curve_name])
