// Content-free push for the tandem phone app (SPEC 10.7, docs/M5-INTERFACES.md 3.5).
//
// The APNs payload is {"aps":{"alert":<fixed text per phase>,...},"phase":"...","opaque":"..."}:
// no thread title, no text, nothing from the session. A tap hands {phase, opaque} to the webview,
// which resolves `opaque` to a thread over the end-to-end session.
//
// Registration: UNUserNotificationCenter authorization, then UIApplication
// registerForRemoteNotifications. The token arrives on the app delegate, which Tauri owns, so the
// two delegate callbacks are added to the delegate's class at load (class_addMethod; nothing of
// the app delegate is replaced when it already implements them, see AppDelegateHook).

import Foundation
import Tauri
import UIKit
import UserNotifications
import WebKit

struct Registration: Encodable {
  let token: String
  let environment: String
  let app_id: String
}

struct PushTap: Encodable {
  let phase: String
  let opaque: String
}

struct PendingTap: Encodable {
  let tap: PushTap?
}

/// Reads `phase`/`opaque` from a notification's userInfo (top level, or under "tandem").
func tapOf(_ info: [AnyHashable: Any]) -> PushTap? {
  let src = (info["tandem"] as? [AnyHashable: Any]) ?? info
  guard let phase = src["phase"] as? String, let opaque = src["opaque"] as? String else { return nil }
  // Only the documented phases; anything else is not ours.
  let phases: Set<String> = ["waiting_for_approval", "waiting_for_input", "completed", "failed"]
  guard phases.contains(phase), opaque.count <= 128 else { return nil }
  return PushTap(phase: phase, opaque: opaque)
}

/// `sandbox` for development-signed builds, `production` otherwise (TestFlight, App Store),
/// from the embedded provisioning profile's aps-environment entitlement.
func apsEnvironment() -> String {
  guard let url = Bundle.main.url(forResource: "embedded", withExtension: "mobileprovision"),
    let data = try? Data(contentsOf: url),
    let text = String(data: data, encoding: .isoLatin1),
    let start = text.range(of: "<plist"),
    let end = text.range(of: "</plist>")
  else { return "production" }
  let plist = String(text[start.lowerBound..<end.upperBound])
  guard let pdata = plist.data(using: .utf8),
    let dict = try? PropertyListSerialization.propertyList(from: pdata, format: nil) as? [String: Any],
    let ents = dict["Entitlements"] as? [String: Any],
    let env = ents["aps-environment"] as? String
  else { return "production" }
  return env == "development" ? "sandbox" : "production"
}

class TandemPushPlugin: Plugin, UNUserNotificationCenterDelegate {
  static weak var shared: TandemPushPlugin?
  private var pendingRegister: [Invoke] = []
  private var pendingTap: PushTap?
  private let lock = NSLock()

  override func load(webview: WKWebView) {
    TandemPushPlugin.shared = self
    UNUserNotificationCenter.current().delegate = self
    AppDelegateHook.install()
  }

  @objc public func register(_ invoke: Invoke) {
    UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { granted, error in
      if let error = error {
        invoke.reject(error.localizedDescription)
        return
      }
      guard granted else {
        invoke.reject("notifications are turned off for tandem in Settings")
        return
      }
      guard AppDelegateHook.missing.isEmpty else {
        invoke.reject("push registration is not wired to the app delegate: \(AppDelegateHook.missing)")
        return
      }
      self.lock.lock()
      self.pendingRegister.append(invoke)
      self.lock.unlock()
      DispatchQueue.main.async { UIApplication.shared.registerForRemoteNotifications() }
    }
  }

  @objc public func take_pending_tap(_ invoke: Invoke) {
    lock.lock()
    let tap = pendingTap
    pendingTap = nil
    lock.unlock()
    invoke.resolve(PendingTap(tap: tap))
  }

  func didRegister(token: Data) {
    let hex = token.map { String(format: "%02x", $0) }.joined()
    let reg = Registration(token: hex, environment: apsEnvironment(), app_id: Bundle.main.bundleIdentifier ?? "")
    for invoke in drainRegister() { invoke.resolve(reg) }
  }

  func didFailToRegister(error: Error) {
    for invoke in drainRegister() { invoke.reject("APNs registration failed: \(error.localizedDescription)") }
  }

  private func drainRegister() -> [Invoke] {
    lock.lock()
    defer { lock.unlock() }
    let all = pendingRegister
    pendingRegister = []
    return all
  }

  // Foreground: the app is live and already shows the state; no banner.
  func userNotificationCenter(
    _ center: UNUserNotificationCenter, willPresent notification: UNNotification,
    withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
  ) {
    completionHandler([])
  }

  func userNotificationCenter(
    _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
    withCompletionHandler completionHandler: @escaping () -> Void
  ) {
    defer { completionHandler() }
    guard let tap = tapOf(response.notification.request.content.userInfo) else { return }
    // Kept for take_pending_tap (cold start: the webview is not listening yet) and sent now.
    lock.lock()
    pendingTap = tap
    lock.unlock()
    try? trigger("tap", data: tap)
  }
}

/// Adds the APNs token callbacks to the app delegate's class (tao's, which does not implement
/// them), forwarding to the plugin. If a delegate already implements one, it is left alone and
/// registration reports that instead of silently never resolving.
enum AppDelegateHook {
  private static var installed = false
  static private(set) var missing: [String] = []

  static func install() {
    guard !installed, let delegate = UIApplication.shared.delegate else { return }
    installed = true
    let cls: AnyClass = type(of: delegate)
    add(
      cls,
      #selector(UIApplicationDelegate.application(_:didRegisterForRemoteNotificationsWithDeviceToken:)),
      #selector(Shim.tandem_didRegister(_:token:)))
    add(
      cls,
      #selector(UIApplicationDelegate.application(_:didFailToRegisterForRemoteNotificationsWithError:)),
      #selector(Shim.tandem_didFail(_:error:)))
  }

  private static func add(_ cls: AnyClass, _ sel: Selector, _ impl: Selector) {
    guard let m = class_getInstanceMethod(Shim.self, impl),
      class_addMethod(cls, sel, method_getImplementation(m), method_getTypeEncoding(m))
    else {
      missing.append(NSStringFromSelector(sel))
      NSLog("tandem-push: app delegate already implements %@; not hooked", NSStringFromSelector(sel))
      return
    }
  }
}

/// The method bodies `AppDelegateHook` adds to the delegate class (same type encodings as the
/// UIApplicationDelegate methods: object, object).
class Shim: NSObject {
  @objc func tandem_didRegister(_ app: UIApplication, token: Data) {
    TandemPushPlugin.shared?.didRegister(token: token)
  }

  @objc func tandem_didFail(_ app: UIApplication, error: Error) {
    TandemPushPlugin.shared?.didFailToRegister(error: error)
  }
}

@_cdecl("init_plugin_tandem_push")
public func initPlugin() -> Plugin {
  return TandemPushPlugin()
}
