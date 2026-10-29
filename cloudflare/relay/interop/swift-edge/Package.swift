// swift-tools-version: 5.9
import Foundation
import PackageDescription

// Edge-aware client interop: drives the relay_url-aware WhisperaLink (RelayClient.relayURL,
// RelayMailbox edge WebSocket + dual drain, send fallback) against a local `wrangler dev` relay
// and a local whispera-server origin. Needs whispera-components feat/cloudflare-relay or later.
// WHISPERA_COMPONENTS_PATH points at a whispera-components checkout (default: the sibling repo).
let components = ProcessInfo.processInfo.environment["WHISPERA_COMPONENTS_PATH"] ?? "../../../../../whispera-components"

// SwiftPM names a path dependency after its directory.
let componentsIdentity = URL(fileURLWithPath: components).lastPathComponent

let package = Package(
	name: "edge-client-interop",
	platforms: [.macOS(.v14)],
	dependencies: [.package(path: components)],
	targets: [
		.executableTarget(
			name: "EdgeClientInterop",
			dependencies: [.product(name: "WhisperaLink", package: componentsIdentity)])
	]
)
