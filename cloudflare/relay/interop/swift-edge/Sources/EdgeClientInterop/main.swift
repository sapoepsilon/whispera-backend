import Foundation
import WhisperaLink

// Usage: EdgeClientInterop <origin-url> <edge-url> <token>
// Needs whispera-components with the edge relay support (feat/cloudflare-relay). Checks the
// client flow end to end against a local origin advertising relay_url + wrangler dev:
// relay_url discovery, sends to the edge, the Mac's RelayMailbox receiving over the edge
// WebSocket, the dual-mailbox drain (mail queued on the origin), and send fallback.

let args = CommandLine.arguments
guard args.count == 4, let origin = URL(string: args[1]), let edge = URL(string: args[2]) else {
	FileHandle.standardError.write(Data("usage: EdgeClientInterop <origin> <edge> <token>\n".utf8))
	exit(2)
}
let token = args[3]

var passed = 0
func check(_ ok: Bool, _ what: String) {
	guard ok else {
		print("FAIL \(what)")
		exit(1)
	}
	passed += 1
	print("PASS \(what)")
}

actor Inbox {
	var received: [ReceivedLinkMessage] = []
	var events: [String] = []
	func add(_ m: ReceivedLinkMessage) { received.append(m) }
	func note(_ e: String) { events.append(e) }
	func waitFor(count: Int, timeout: TimeInterval = 8) async -> Bool {
		let deadline = Date().addingTimeInterval(timeout)
		while received.count < count && Date() < deadline { try? await Task.sleep(nanoseconds: 100_000_000) }
		return received.count >= count
	}
	func waitForEvent(_ prefix: String, timeout: TimeInterval = 8) async -> Bool {
		let deadline = Date().addingTimeInterval(timeout)
		while !events.contains(where: { $0.hasPrefix(prefix) }) && Date() < deadline {
			try? await Task.sleep(nanoseconds: 100_000_000)
		}
		return events.contains(where: { $0.hasPrefix(prefix) })
	}
}

struct Party {
	let link: SoftwareSigningKey
	let kem: SoftwareAgreementKey
	let device: PublicDevice
	let client: RelayClient
}

func register(_ name: String, _ platform: Platform) async throws -> Party {
	let link = SoftwareSigningKey(), kem = SoftwareAgreementKey()
	let device = try await RelayClient.register(
		baseURL: origin, accountToken: token,
		RegisterDeviceRequest(
			name: name, platform: platform, link_pubkey: link.publicKey.x963Base64,
			approve_pubkey: SoftwareSigningKey().publicKey.x963Base64,
			kem_pubkey: try KEMKeyRecord.sign(kem.publicKey, linkKey: link).base64))
	return Party(link: link, kem: kem, device: device, client: RelayClient(baseURL: origin, deviceID: device.device_id, linkKey: link))
}

let mac = try await register("Edge Mac", .macos)
let phone = try await register("Edge Phone", .ios)

let health = try await phone.client.refreshRelayURL()
_ = try await mac.client.refreshRelayURL()
check(health.relay_url != nil && phone.client.relayURL?.port == edge.port, "origin /v1/health advertises relay_url; client adopts \(phone.client.relayURL?.absoluteString ?? "nil")")

// Wait for the origin's device webhook to reach the edge KV.
for _ in 0..<50 {
	if (try? await phone.client.messages(host: .edge)) != nil { break }
	try await Task.sleep(nanoseconds: 200_000_000)
}

let peers = try await phone.client.peers()
let macView = AccountDevices(classifying: peers, selfID: mac.device.device_id)
let phoneView = AccountDevices(classifying: peers, selfID: phone.device.device_id)
guard let macForPhone = phoneView.peer(mac.device.device_id) else { check(false, "mac visible to phone"); exit(1) }

let inbox = Inbox()
let mailbox = RelayMailbox(
	client: mac.client, agreementKey: mac.kem, devices: { _ in macView }, wait: 10,
	handler: { m in await inbox.add(m) }, socketPingInterval: 5, edgeCheckInterval: 1)
await mailbox.setEventObserver { e in
	if case .edgeSocket(let d) = e { Task { await inbox.note("socket:\(d)") } }
	if case .fetchFailed(let d) = e { Task { await inbox.note("fetchFailed:\(d)") } }
}
await mailbox.start()
let opened = await inbox.waitForEvent("socket:")
check(opened, "Mac RelayMailbox opens the edge WebSocket (\(await inbox.events.first ?? "-"))")

// 1. Phone -> edge (HTTP) -> Mac over the WebSocket.
let fallbacks = Fallbacks()
final class Fallbacks: @unchecked Sendable {
	private let lock = NSLock()
	private var items: [String] = []
	func add(_ s: String) { lock.withLock { items.append(s) } }
	var count: Int { lock.withLock { items.count } }
}
phone.client.setFallbackObserver { fallbacks.add($0) }
let t0 = Date()
_ = try await phone.client.send(.approveConfirmed(deviceID: phone.device.device_id), to: macForPhone)
var ok = await inbox.waitFor(count: 1)
check(ok && fallbacks.count == 0, String(format: "phone send went to the edge, Mac mailbox received it in %.2f s", Date().timeIntervalSince(t0)))
try await Task.sleep(nanoseconds: 500_000_000)
let edgeLeft = try await mac.client.messages(host: .edge)
check(edgeLeft.isEmpty, "Mac acked the edge message over the socket (edge mailbox empty)")

// 2. Dual drain: mail queued on the origin (an older client or a fallback send) still arrives.
let originOnly = RelayClient(baseURL: origin, deviceID: phone.device.device_id, linkKey: phone.link)
_ = try await originOnly.send(.unpaired(deviceID: phone.device.device_id), to: macForPhone)
ok = await inbox.waitFor(count: 2, timeout: 15)
check(ok, "message queued on the origin mailbox is drained by the same RelayMailbox")
let originLeft = try await mac.client.messages(host: .origin)
check(originLeft.isEmpty, "origin message acked on the origin")

// 3. Send fallback: edge unreachable (connect refused) -> one retry on the origin with a new nonce.
let deadEdge = RelayClient(baseURL: origin, deviceID: phone.device.device_id, linkKey: phone.link, relayURL: URL(string: "http://127.0.0.1:1")!)
deadEdge.setFallbackObserver { fallbacks.add($0) }
_ = try await deadEdge.send(.approveConfirmed(deviceID: phone.device.device_id), to: macForPhone)
ok = await inbox.waitFor(count: 3, timeout: 15)
check(ok && fallbacks.count == 1, "edge connect refused -> send fell back to the origin and was delivered")

let kinds = await inbox.received.map { $0.message }
check(kinds.count == 3 && kinds[0] == .approveConfirmed(deviceID: phone.device.device_id) && kinds[1] == .unpaired(deviceID: phone.device.device_id),
	"payloads intact and in order")
await mailbox.stop()
print("ALL \(passed) EDGE-CLIENT CHECKS PASSED")
