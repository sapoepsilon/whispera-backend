import { describe, expect, it } from "vitest";
import { adminCanonical, adminSign } from "../src/admin";
import { decodeBase64Strict, derToP1363, importLinkKey, isValidDeviceId, isValidNonce, parseTimestamp, stringToSign, verifyDerB64, verifyRequest } from "../src/wl1";
import vectors from "./fixtures/wl1-v1.json";

const ra = vectors.request_auth;
const enc = new TextEncoder();

describe("WL1 vectors shared with crates/proto", () => {
  it("builds the same string to sign", async () => {
    const sts = await stringToSign(ra.method, ra.path, enc.encode(ra.body_utf8), ra.timestamp, ra.nonce, ra.device_id);
    expect(sts).toBe(ra.string_to_sign_utf8);
  });

  it("verifies the Rust/CryptoKit DER signature", async () => {
    const key = await importLinkKey(vectors.link.public_x963_b64);
    expect(key).not.toBeNull();
    expect(await verifyDerB64(key!, ra.string_to_sign_utf8, ra.signature_der_b64)).toBe(true);
    expect(await verifyDerB64(key!, ra.string_to_sign_utf8 + "x", ra.signature_der_b64)).toBe(false);
    const other = await importLinkKey(vectors.approve.public_x963_b64);
    expect(await verifyDerB64(other!, ra.string_to_sign_utf8, ra.signature_der_b64)).toBe(false);
  });

  it("applies skew then signature like verify_request", async () => {
    const key = (await importLinkKey(vectors.link.public_x963_b64))!;
    const h = { deviceId: ra.device_id, timestamp: ra.timestamp, nonce: ra.nonce, signature: ra.signature_der_b64 };
    const body = enc.encode(ra.body_utf8);
    const ts = Number(ra.timestamp);
    expect(await verifyRequest(key, h, "post", ra.path, body, ts + 60, 60)).toBe("ok");
    expect(await verifyRequest(key, h, "POST", ra.path, body, ts - 61, 60)).toBe("auth_clock_skew");
    expect(await verifyRequest(key, h, "POST", ra.path + "?x", body, ts, 60)).toBe("auth_bad_signature");
    expect(await verifyRequest(key, h, "POST", ra.path, enc.encode("{}"), ts, 60)).toBe("auth_bad_signature");
    for (const bad of ["", "abc", "+1791158400", "1791158400 ", "99999999999999999999"]) {
      expect(await verifyRequest(key, { ...h, timestamp: bad }, "POST", ra.path, body, ts, 60)).toBe("auth_clock_skew");
    }
  });

  it("never throws on garbage signatures", async () => {
    const key = (await importLinkKey(vectors.link.public_x963_b64))!;
    for (const s of ["", "!!!", "AAAA", "MAYCAQACAQA=", "A".repeat(10_000)]) {
      expect(await verifyDerB64(key, "m", s)).toBe(false);
    }
  });

  it("converts DER to P1363 with padding and leading zeros", () => {
    const der = decodeBase64Strict(ra.signature_der_b64)!;
    const p = derToP1363(der)!;
    expect(p.length).toBe(64);
    // r = 00 9f a5 ..., s = 00 bc 07 ...: the sign bytes are stripped.
    expect(p[0]).toBe(0x9f);
    expect(p[32]).toBe(0xbc);
    expect(derToP1363(Uint8Array.of(0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02))).toEqual(
      Uint8Array.from([...new Uint8Array(31), 1, ...new Uint8Array(31), 2]),
    );
    expect(derToP1363(Uint8Array.of(0x30, 0x07, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02))).toBeNull();
  });

  it("validates ids, nonces, timestamps and strict base64", () => {
    expect(isValidDeviceId("dev_aaaaaaaaaaaaaaaaaaaaaaaa")).toBe(true);
    expect(isValidDeviceId("dev_aaaaaaaaaaaaaaaaaaaaaaa1")).toBe(false);
    expect(isValidDeviceId("dev_AAAAAAAAAAAAAAAAAAAAAAAA")).toBe(false);
    expect(isValidNonce("q2Vh8m0Zr8G0xk3p1n9Yxw")).toBe(true);
    expect(isValidNonce("q2Vh8m0Zr8G0xk3p1n9Yx=")).toBe(false);
    expect(parseTimestamp("-5")).toBe(-5);
    expect(parseTimestamp("1e9")).toBeNull();
    expect(decodeBase64Strict("AAEC")).toEqual(Uint8Array.of(0, 1, 2));
    expect(decodeBase64Strict("AAE")).toBeNull();
    expect(decodeBase64Strict("AA EC")).toBeNull();
    expect(decodeBase64Strict("not base64!")).toBeNull();
  });
});

describe("WLADM1 admin HMAC", () => {
  // Same vector as the Rust origin's admin HMAC test (crates/server): both sides must agree.
  it("matches the shared vector", async () => {
    const body = enc.encode('{"devices":[]}');
    expect(await adminCanonical("post", "/admin/v1/devices", "1791158400", body)).toBe(
      "WLADM1\nPOST\n/admin/v1/devices\n1791158400\nf7d5d95e2efc41c3038a634cd2d8fdef61c26847cee8819598ade0f2f62e26d2",
    );
    expect(await adminSign("test-secret", "POST", "/admin/v1/devices", "1791158400", body)).toBe(
      "55815c97f311f990f6706af355fb794499f9b9cce8a221c8dca8c76c4b7585c1",
    );
  });
});
