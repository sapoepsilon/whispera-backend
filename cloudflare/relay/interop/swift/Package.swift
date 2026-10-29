// swift-tools-version: 5.9
import Foundation
import PackageDescription

// Interop client: drives the shipping WhisperaLink Swift code (RelayClient, WL1 SignedHeaders,
// SealedEnvelope) against a local `wrangler dev` relay + local whispera-server origin.
// WHISPERA_COMPONENTS_PATH points at a whispera-components checkout (default: the sibling repo).
let components = ProcessInfo.processInfo.environment["WHISPERA_COMPONENTS_PATH"] ?? "../../../../../whispera-components"

// SwiftPM names a path dependency after its directory.
let componentsIdentity = URL(fileURLWithPath: components).lastPathComponent

let package = Package(
	name: "relay-interop",
	platforms: [.macOS(.v14)],
	dependencies: [.package(path: components)],
	targets: [
		.executableTarget(
			name: "RelayInterop",
			dependencies: [.product(name: "WhisperaLink", package: componentsIdentity)])
	]
)
