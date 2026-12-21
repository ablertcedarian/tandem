// swift-tools-version:5.9
// The tandem-push iOS plugin (built by `tauri ios build` through tauri-plugin's ios_path).
import PackageDescription

let package = Package(
  name: "tauri-plugin-tandem-push",
  platforms: [.iOS(.v15)],
  products: [
    .library(name: "tauri-plugin-tandem-push", type: .static, targets: ["TandemPushPlugin"])
  ],
  dependencies: [
    .package(name: "Tauri", path: "../.tauri/tauri-api")
  ],
  targets: [
    .target(
      name: "TandemPushPlugin",
      dependencies: [.byName(name: "Tauri")],
      path: "Sources/TandemPushPlugin"
    ),
    .testTarget(
      name: "TandemPushPluginTests",
      dependencies: ["TandemPushPlugin"],
      path: "Tests/TandemPushPluginTests"
    ),
  ]
)
