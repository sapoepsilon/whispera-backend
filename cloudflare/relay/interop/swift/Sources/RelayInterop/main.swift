import Foundation
import WhisperaLink

// Usage: RelayInterop <origin-url> <edge-url> <token-a> <token-b>
// Registers devices on the origin (whispera-server), then exercises the edge relay
// (wrangler dev) with the unmodified WhisperaLink RelayClient over HTTP, plus the new
// WebSocket route using the same WL1 signer. Exits non-zero on the first failed check.

let args = CommandLine.arguments
guard args.count == 5, let origin = URL(string: args[1]), let edge = URL(string: args[2]) else {
	FileHandle.standardError.write(Data("usage: RelayInterop <origin> <edge> <token-a> <token-b>\n".utf8))
	exit(2)
}
let tokenA = args[3], tokenB = args[4]

var passed = 0
func check(_ ok: Bool, _ what: String) {
	if ok {
		passed += 1
		print("PASS \(what)")
	} else {
		print("FAIL \(what)")
		exit(1)
	}
}

func expectError(_ code: String, _ what: String, _ body: () async throws -> Void) async {
	do {
		try await body()
		check(false, "\(what) (no error)")
	} catch let e as LinkError {
		check(e.code == code, "\(what) -> \(e.status) \(e.code)")
	} catch {
		check(false, "\(what) (\(error))")
	}
}

struct Party {
	let link: SoftwareSigningKey
	let kem: SoftwareAgreementKey
	let device: PublicDevice
	let edge: RelayClient
	let origin: RelayClient
}

func register(_ name: String, _ platform: Platform, token: String, clock: @escaping @Sendable () -> Date = { Date() }) async throws -> Party {
	let link = SoftwareSigningKey(), kem = SoftwareAgreementKey()
	let device = try await RelayClient.register(
		baseURL: origin, accountToken: token,
		RegisterDeviceRequest(
			name: name, platform: platform, link_pubkey: link.publicKey.x963Base64,
			approve_pubkey: SoftwareSigningKey().publicKey.x963Base64,
			kem_pubkey: try KEMKeyRecord.sign(kem.publicKey, linkKey: link).base64))
	return Party(
		link: link, kem: kem, device: device,
		edge: RelayClient(baseURL: edge, deviceID: device.device_id, linkKey: link, clock: clock),
		origin: RelayClient(baseURL: origin, deviceID: device.device_id, linkKey: link))
}

/// Waits until the origin's device webhook has reached the edge's KV.
func waitUntilEdgeKnows(_ p: Party) async throws {
	for _ in 0..<50 {
		do {
			_ = try await p.edge.messages()
			return
		} catch let e as LinkError where e.code == "auth_unknown_device" {
			try await Task.sleep(nanoseconds: 200_000_000)
		}
	}
	throw LinkError(code: "sync_timeout", message: "edge never learned \(p.device.device_id)", status: 0)
}

func rawSigned(_ p: Party, _ method: String, _ path: String, query: [(String, String)] = [], body: Data? = nil, nonce: String = LinkCrypto.makeNonce()) throws -> URLRequest {
	try p.edge.signedRequest(method: method, path: path, query: query, body: body, nonce: nonce)
}

func errorCode(_ data: Data) -> String? {
	((try? JSONSerialization.jsonObject(with: data)) as? [String: Any]).flatMap { ($0["error"] as? [String: Any])?["code"] as? String }
}

let health = try await RelayClient.health(baseURL: edge)
check(health.service == "whispera-relay", "edge /v1/health decodes as BackendHealth (\(health.service))")

let mac = try await register("Interop Mac", .macos, token: tokenA)
let phone = try await register("Interop Phone", .ios, token: tokenA)
let outsider = try await register("Other account", .ios, token: tokenB)
try await waitUntilEdgeKnows(mac)
try await waitUntilEdgeKnows(phone)
try await waitUntilEdgeKnows(outsider)
check(true, "origin register -> WLADM1 webhook -> edge KV for 3 devices")

// Peers come from the phone so the Mac never makes a WL1 call to the origin: its last_seen_at
// on the origin can then only come from the edge presence hook (checked by run.sh).
let peers = try await phone.origin.peers()
let macRecord = try XCTUnwrapLike(peers.first { $0.device_id == mac.device.device_id }, "mac in peers")
func XCTUnwrapLike<T>(_ v: T?, _ what: String) throws -> T {
	guard let v else { throw LinkError(code: "missing", message: what, status: 0) }
	return v
}

// 1. Sealed E2E envelope over the edge, HTTP long poll, open, ack.
let secret = Data("relayed through Cloudflare".utf8)
let sent = try await phone.edge.send(secret, to: macRecord, ttl: 120)
check(sent.seq > 0, "phone RelayClient.send (sealed envelope) via edge -> seq \(sent.seq)")
var inbox = try await mac.edge.messages(after: 0, wait: 5)
check(inbox.count == 1 && inbox[0].from == phone.device.device_id, "mac RelayClient.messages(wait:) via edge")
let opened = try mac.edge.open(inbox[0], peers: peers, agreementKey: mac.kem)
check(opened == secret, "mac opens the sealed envelope (E2E intact through the edge)")
check(try await mac.edge.ack(upTo: inbox[0].seq) == 1, "mac RelayClient.ack via edge")

// 2. Long poll is woken by a send.
let started = Date()
async let woken = mac.edge.messages(after: inbox[0].seq, wait: 20)
try await Task.sleep(nanoseconds: 500_000_000)
_ = try await phone.edge.send(Data("wake".utf8), to: macRecord)
inbox = try await woken
let latency = Date().timeIntervalSince(started)
check(inbox.count == 1 && latency < 3, String(format: "long poll woken by send in %.2f s", latency))
_ = try await mac.edge.ack(upTo: inbox[0].seq)

// 3. 32 KiB api_response-sized frames, one POST each.
let chunk = Data(repeating: 0x5a, count: RelayAPI.maxChunk)
var lastSeq: Int64 = inbox[0].seq
for _ in 0..<6 { lastSeq = try await phone.edge.send(chunk, to: macRecord).seq }
inbox = try await mac.edge.messages(after: inbox[0].seq)
let chunksOK = try inbox.allSatisfy { try mac.edge.open($0, peers: peers, agreementKey: mac.kem) == chunk }
check(inbox.count == 6 && chunksOK,
	"6 x 32 KiB sealed frames round-trip")
_ = try await mac.edge.ack(upTo: lastSeq)

// 4. SSE stream.
let streamTask = Task { () -> RelayMessage? in
	for try await m in mac.edge.stream(after: lastSeq) { return m }
	return nil
}
try await Task.sleep(nanoseconds: 300_000_000)
_ = try await phone.edge.send(Data("sse".utf8), to: macRecord)
let streamed = try await streamTask.value
check(streamed.map { try? mac.edge.open($0, peers: peers, agreementKey: mac.kem) } == Data("sse".utf8), "RelayClient.stream (SSE) via edge")
if let s = streamed { lastSeq = s.seq; _ = try await mac.edge.ack(upTo: s.seq) }

// 5. Replay: the exact same signed bytes twice.
let replayReq = try rawSigned(mac, "GET", "/v1/relay/messages", query: [("after", String(lastSeq))])
let (_, r1) = try await URLSession.shared.data(for: replayReq)
let (d2, r2) = try await URLSession.shared.data(for: replayReq)
check((r1 as? HTTPURLResponse)?.statusCode == 200 && (r2 as? HTTPURLResponse)?.statusCode == 401 && errorCode(d2) == "auth_replay",
	"replayed WL1 request -> 401 auth_replay")

// 6. Bad signature: body differs from what was signed.
var tampered = try rawSigned(phone, "POST", "/v1/relay/ack", body: Data(#"{"up_to_seq":1}"#.utf8))
tampered.httpBody = Data(#"{"up_to_seq":2}"#.utf8)
let (d3, r3) = try await URLSession.shared.data(for: tampered)
check((r3 as? HTTPURLResponse)?.statusCode == 401 && errorCode(d3) == "auth_bad_signature", "tampered body -> 401 auth_bad_signature")

// 7. Clock skew: a client 5 min behind gets auth_clock_skew + server_time and RelayClient self-corrects.
let skewed = RelayClient(baseURL: edge, deviceID: phone.device.device_id, linkKey: phone.link, clock: { Date().addingTimeInterval(-300) })
_ = try await skewed.messages()
check(abs(skewed.serverNow - Int64(Date().timeIntervalSince1970)) < 5, "skewed client learns server_time from the edge's auth_clock_skew and retries")

// 8. Cross-account: same keys format, other account -> not_found.
await expectError("not_found", "other-account send") {
	_ = try await outsider.edge.send(RelaySendRequest(to: mac.device.device_id, ciphertext: "AAEC", ttl_s: 60))
}

// 9. WebSocket: WL1-signed upgrade, push delivery, in-socket send, ack, ping.
let wsReq = try rawSigned(mac, "GET", "/v1/relay/ws", query: [("after", String(lastSeq))])
var wsURL = URLComponents(url: wsReq.url!, resolvingAgainstBaseURL: false)!
wsURL.scheme = wsURL.scheme == "https" ? "wss" : "ws"
var upgrade = URLRequest(url: wsURL.url!)
for (k, v) in wsReq.allHTTPHeaderFields ?? [:] { upgrade.setValue(v, forHTTPHeaderField: k) }
let socket = URLSession.shared.webSocketTask(with: upgrade)
socket.resume()
func frame() async throws -> [String: Any] {
	let m = try await socket.receive()
	guard case .string(let s) = m else { return [:] }
	if s == "pong" { return ["raw": "pong"] }
	return (try JSONSerialization.jsonObject(with: Data(s.utf8)) as? [String: Any]) ?? [:]
}
try await socket.send(.string("ping"))
check((try await frame())["raw"] as? String == "pong", "WS upgrade signed by WhisperaLink accepted; ping -> pong")
_ = try await phone.edge.send(Data("ws push".utf8), to: macRecord)
let pushed = try await frame()
let pushedMsg = RelayMessage(
	seq: (pushed["seq"] as! NSNumber).int64Value, from: pushed["from"] as! String, ciphertext: pushed["ciphertext"] as! String,
	expires_at: (pushed["expires_at"] as! NSNumber).int64Value, created_at: (pushed["created_at"] as! NSNumber).int64Value)
let pushedPlain = try mac.edge.open(pushedMsg, peers: peers, agreementKey: mac.kem)
check(pushed["t"] as? String == "msg" && pushedPlain == Data("ws push".utf8),
	"HTTP send by phone pushed over the Mac's WebSocket and opens")
let phonePeers = try await phone.origin.peers()
let phoneRecord = try XCTUnwrapLike(phonePeers.first { $0.device_id == phone.device.device_id }, "phone in peers")
let reply = try SealedEnvelope.seal(
	Data("ws reply".utf8), from: mac.device.device_id, signingKey: mac.link, to: phone.device.device_id,
	recipientKey: try phoneRecord.verifiedAgreementKey()!, now: mac.edge.serverNow)
try await socket.send(.string(String(data: try JSONSerialization.data(withJSONObject: [
	"t": "send", "id": "c1", "to": phone.device.device_id, "ciphertext": reply.base64, "ttl_s": 120,
]), encoding: .utf8)!))
let sentFrame = try await frame()
check(sentFrame["t"] as? String == "sent" && sentFrame["id"] as? String == "c1", "in-socket send acknowledged")
let phoneInbox = try await phone.edge.messages()
let replyPlain = try phoneInbox.first.map { try phone.edge.open($0, peers: phonePeers, agreementKey: phone.kem) }
check(phoneInbox.count == 1 && replyPlain == Data("ws reply".utf8),
	"phone fetches the WS-sent frame over HTTP and opens it")
try await socket.send(.string(#"{"t":"ack","up_to":\#(pushedMsg.seq)}"#))
let acked = try await frame()
check(acked["t"] as? String == "acked" && (acked["deleted"] as? NSNumber)?.intValue == 1, "WS ack frame")

// 10. Revocation on the origin reaches the edge: socket closed 4401, then auth_revoked.
try await RelayClient.revoke(baseURL: origin, accountToken: tokenA, deviceID: mac.device.device_id)
var closeCode = 0
for _ in 0..<50 {
	do { _ = try await socket.receive() } catch { closeCode = socket.closeCode.rawValue; break }
}
check(closeCode == 4401, "origin revoke -> webhook -> edge closes the Mac's socket with 4401 (got \(closeCode))")
await expectError("auth_revoked", "revoked Mac on the edge") { _ = try await mac.edge.messages() }

print("ALL \(passed) CHECKS PASSED")
