import AppKit
import ServiceManagement
import SwiftUI
import UserNotifications

// MARK: - CE Hub UI "Twilight" Design Tokens (WCAG AA Light & Dark)

struct TwilightTheme {
    let dark: Bool

    var frame: Color { dark ? Color(hex: 0x0B0A17) : Color(hex: 0x17142E) }
    var frame2: Color { dark ? Color(hex: 0x15132A) : Color(hex: 0x211D3F) }
    var frameInk: Color { Color(hex: 0xECE9FF) }
    var frameDim: Color { dark ? Color(hex: 0x9E99C6) : Color(hex: 0xAAA5D2) }
    var frameLine: Color { Color.white.opacity(0.09) }

    var canvas: Color { dark ? Color(hex: 0x111119) : Color(hex: 0xFAFAFC) }
    var surface: Color { dark ? Color(hex: 0x181822) : Color(hex: 0xFFFFFF) }
    var hoverSurface: Color { dark ? Color(hex: 0x20202E) : Color(hex: 0xF6F5FB) }
    var sunken: Color { dark ? Color(hex: 0x20202C) : Color(hex: 0xF3F2F8) }
    var rule: Color { dark ? Color.white.opacity(0.09) : Color(hex: 0xE6E5F0) }

    var text: Color { dark ? Color(hex: 0xEDEDF4) : Color(hex: 0x1D1C28) }
    var text2: Color { dark ? Color(hex: 0xBABACB) : Color(hex: 0x4F4E63) }
    var text3: Color { dark ? Color(hex: 0x9090A6) : Color(hex: 0x6C6B80) }

    // Button fills guarantee >= 4.5:1 contrast with onBrand / onCoral in both appearances.
    var brand: Color { dark ? Color(hex: 0xA796FF) : Color(hex: 0x6D5CE0) }
    var brandFill: Color { dark ? Color(hex: 0x6D5CE0) : Color(hex: 0x6D5CE0) }
    var onBrand: Color { Color.white }
    var brandSoft: Color { dark ? Color(hex: 0xA796FF).opacity(0.16) : Color(hex: 0xF1EEFD) }

    var okFill: Color { dark ? Color(hex: 0x6BB594) : Color(hex: 0x5EA384) }
    var okSoft: Color { dark ? Color(hex: 0x6BB594).opacity(0.15) : Color(hex: 0xECF4F0) }

    var warn: Color { dark ? Color(hex: 0xE8B476) : Color(hex: 0x9C6523) }
    var warnFill: Color { dark ? Color(hex: 0xC97D28) : Color(hex: 0xC97D28) }
    var warnSoft: Color { dark ? Color(hex: 0xE09E52).opacity(0.16) : Color(hex: 0xFBF2E6) }

    var coral: Color { dark ? Color(hex: 0xF08B75) : Color(hex: 0xC6533D) }
    var coralFill: Color { dark ? Color(hex: 0xC64B35) : Color(hex: 0xC6533D) }
    var onCoral: Color { Color.white }
    var coralSoft: Color { dark ? Color(hex: 0xE8826B).opacity(0.16) : Color(hex: 0xFBECE9) }
}

extension Color {
    init(hex: UInt32, opacity: Double = 1.0) {
        self.init(
            .sRGB,
            red: Double((hex >> 16) & 0xFF) / 255.0,
            green: Double((hex >> 8) & 0xFF) / 255.0,
            blue: Double(hex & 0xFF) / 255.0,
            opacity: opacity
        )
    }
}

// MARK: - Interactive Button Styles (Hover & Press Feedback)

struct HoverCardButtonStyle: ButtonStyle {
    let theme: TwilightTheme
    var cornerRadius: CGFloat = 16
    var borderColor: Color? = nil

    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .fill(isHovered ? theme.hoverSurface : theme.surface)
            )
            .overlay(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(borderColor ?? theme.rule, lineWidth: 1)
            )
            .opacity(configuration.isPressed ? 0.84 : 1.0)
            .onHover { isHovered = $0 }
    }
}

struct PillActionButtonStyle: ButtonStyle {
    let fill: Color
    let foreground: Color

    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(Capsule().fill(fill.opacity(isHovered ? 0.88 : 1.0)))
            .foregroundStyle(foreground)
            .opacity(configuration.isPressed ? 0.78 : 1.0)
            .onHover { isHovered = $0 }
    }
}

// MARK: - Data Models (exact match to engine/src/client_control.rs & client_update.rs)

struct OfflineStatusPayload: Decodable {
    let offline: Bool?
    let starting: Bool?
    let message: String?
}

struct SentinelState: Decodable {
    let version: Int?
    let generatedAt: Int64?
    let trafficLight: String
    let hubChecked: Bool?
    let connectionCount: Int
    let snapshot: Snapshot
    let service: ServiceStatus?
    let serviceError: String?
    let harnesses: [HarnessHealth]
    let manualAttention: [ManualAttention]
    let actionReasons: [String]
    let unmonitoredActivity: [UnmonitoredRepo]
    let snoozedUntil: Int64?
    let snoozed: Bool

    enum CodingKeys: String, CodingKey {
        case version
        case generatedAt = "generated_at"
        case trafficLight = "traffic_light"
        case hubChecked = "hub_checked"
        case connectionCount = "connection_count"
        case snapshot, service
        case serviceError = "service_error"
        case harnesses
        case manualAttention = "manual_attention"
        case actionReasons = "action_reasons"
        case unmonitoredActivity = "unmonitored_activity"
        case snoozedUntil = "snoozed_until"
        case snoozed
    }
}

struct Snapshot: Decodable {
    let connections: [ConnectionEntry]
}

struct ConnectionEntry: Decodable, Identifiable {
    let root: String
    let hub: String
    let repository: String
    let health: AnyHealth?
    let helperIssues: [String]?

    var id: String { "\(hub)|\(root)" }

    enum CodingKeys: String, CodingKey {
        case root, hub, repository, health
        case helperIssues = "helper_issues"
    }
}

struct AnyHealth: Decodable {
    let state: String
    let label: String
    let isHealthy: Bool

    init(from decoder: Decoder) throws {
        if let single = try? decoder.singleValueContainer(),
           let str = try? single.decode(String.self) {
            self.state = str
            self.isHealthy = Self.healthyStates.contains(str)
            self.label = Self.prettyLabel(str)
            return
        }
        if let container = try? decoder.container(keyedBy: CodingKeys.self),
           let st = try? container.decode(String.self, forKey: .state) {
            self.state = st
            self.isHealthy = Self.healthyStates.contains(st)
            self.label = Self.prettyLabel(st)
            return
        }
        self.state = "unknown"
        self.isHealthy = false
        self.label = "Status unknown"
    }

    var needsSignIn: Bool {
        Self.signInStates.contains(state)
    }

    private static let healthyStates: Set<String> = [
        "authenticated", "renewal_pending", "configured", "reachable", "ok", "connected", "unchecked", "not_checked",
    ]

    private static let signInStates: Set<String> = [
        "no_usable_token", "expired", "revoked", "renewal_failed",
    ]

    private static func prettyLabel(_ raw: String) -> String {
        switch raw {
        case "authenticated": return "Authenticated"
        case "renewal_pending": return "Connected (renewing)"
        case "configured", "not_checked", "unchecked": return "Connected"
        case "reachable", "ok", "connected": return "Reachable"
        case "no_usable_token": return "Sign-in required"
        case "expired": return "Session expired"
        case "revoked": return "Session revoked"
        case "renewal_failed": return "Token renewal failed"
        case "unreachable": return "Hub unreachable"
        default: return raw.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    enum CodingKeys: String, CodingKey {
        case state
    }
}

struct ServiceStatus: Decodable {
    let running: Bool?
    let installed: Bool?
    let recoveryPending: Bool?
    let autoUpdate: AutoUpdateInfo?

    enum CodingKeys: String, CodingKey {
        case running, installed
        case recoveryPending = "recovery_pending"
        case autoUpdate = "auto_update"
    }
}

struct AutoUpdateInfo: Decodable {
    let enabled: Bool
}

struct HarnessHealth: Decodable, Identifiable {
    let agent: String
    let label: String
    let installed: Bool
    let userScopeInstalled: Bool
    let configuredInConnections: Bool
    let wired: Bool
    let helperIssues: [String]
    let manualAttention: [ManualAttention]

    var id: String { agent }

    var isHealthy: Bool {
        wired && helperIssues.isEmpty && manualAttention.isEmpty
    }

    enum CodingKeys: String, CodingKey {
        case agent, label, installed, wired
        case userScopeInstalled = "user_scope_installed"
        case configuredInConnections = "configured_in_connections"
        case helperIssues = "helper_issues"
        case manualAttention = "manual_attention"
    }
}

struct ManualAttention: Decodable, Identifiable {
    let agent: String
    let kind: String?
    let summary: String?
    let action: String?

    var id: String { "\(agent)-\(kind ?? "attn")" }
}

struct UnmonitoredRepo: Decodable, Identifiable {
    let root: String
    let repository: String
    let dirtyPaths: [String]

    var id: String { root }

    enum CodingKeys: String, CodingKey {
        case root, repository
        case dirtyPaths = "dirty_paths"
    }
}

struct WorkspaceHubGroup: Identifiable {
    let origin: String
    let displayHost: String
    let repoCount: Int
    let primaryRoot: String?
    let isHealthy: Bool
    let needsSignIn: Bool
    let healthDetail: String

    var id: String { origin }
}

struct CloudTokenSummary: Identifiable {
    let id: String
    let name: String
    let detail: String
}

struct EphemeralCloudToken {
    let name: String
    let secret: String
    let hub: String

    var maskedPreview: String {
        let prefix = String(secret.prefix(10))
        return "\(prefix)••••••••"
    }
}

enum CloudEnvironmentTarget: String, CaseIterable, Identifiable {
    case cloudAgents = "Cloud Agents"
    case codespaces = "Codespaces"
    case sshRemote = "SSH / Remote"
    case devpod = "DevPod"

    var id: String { rawValue }
}

enum HubConnectMode: String, CaseIterable, Identifiable {
    case cloud = "AgentSCM Cloud"
    case localCe = "Local CE Hub"
    case selfHosted = "Self-Hosted Hub"

    var id: String { rawValue }

    var subtitle: String {
        switch self {
        case .cloud: return "Hosted at app.agentscm.ai"
        case .localCe: return "Local only on 127.0.0.1:7332"
        case .selfHosted: return "Your team's own Hub URL"
        }
    }
}

struct SentinelAlert: Identifiable {
    let id: String
    let isCritical: Bool
    let title: String
    let detail: String
    let actionLabel: String
    let action: () -> Void
}

struct ActionLogState {
    let title: String
    let command: String
    let args: [String]
    var isRunning: Bool
    var succeeded: Bool?
    var output: String
}

struct ProcessResult: Sendable {
    let exitCode: Int32
    let stdout: String
    let stderr: String
}

// MARK: - Safe Async Process Runner (Zero >64 KB Pipe Deadlock, Zero Thread.sleep)

enum ProcessRunner {
    private static let ioQueue = DispatchQueue(label: "dev.agentscm.process-io", qos: .userInitiated, attributes: .concurrent)

    static func run(
        executable: URL,
        arguments: [String],
        timeoutSeconds: TimeInterval = 20
    ) async -> ProcessResult {
        await withCheckedContinuation { continuation in
            ioQueue.async {
                let p = Process()
                p.executableURL = executable
                p.arguments = arguments
                p.standardInput = FileHandle.nullDevice

                var env = ProcessInfo.processInfo.environment
                let basePath = env["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin"
                env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:\(basePath)"
                p.environment = env

                let outPipe = Pipe()
                let errPipe = Pipe()
                p.standardOutput = outPipe
                p.standardError = errPipe

                final class BufferBox: @unchecked Sendable {
                    private let lock = NSLock()
                    private var stdoutData = Data()
                    private var stderrData = Data()
                    private var timedOut = false
                    private var finished = false

                    func appendStdout(_ d: Data) { lock.lock(); stdoutData.append(d); lock.unlock() }
                    func appendStderr(_ d: Data) { lock.lock(); stderrData.append(d); lock.unlock() }
                    func markTimedOut() { lock.lock(); timedOut = true; lock.unlock() }
                    func takeFinished() -> Bool {
                        lock.lock(); defer { lock.unlock() }
                        if finished { return false }
                        finished = true
                        return true
                    }
                    func snapshot() -> (Data, Data, Bool) {
                        lock.lock(); defer { lock.unlock() }
                        return (stdoutData, stderrData, timedOut)
                    }
                }

                let box = BufferBox()
                let readGroup = DispatchGroup()

                readGroup.enter()
                ioQueue.async {
                    let data = outPipe.fileHandleForReading.readDataToEndOfFile()
                    box.appendStdout(data)
                    readGroup.leave()
                }
                readGroup.enter()
                ioQueue.async {
                    let data = errPipe.fileHandleForReading.readDataToEndOfFile()
                    box.appendStderr(data)
                    readGroup.leave()
                }

                let timer = DispatchSource.makeTimerSource(queue: ioQueue)
                timer.schedule(deadline: .now() + timeoutSeconds)
                timer.setEventHandler {
                    if p.isRunning {
                        box.markTimedOut()
                        p.terminate()
                        ioQueue.asyncAfter(deadline: .now() + 1.0) {
                            if p.isRunning {
                                kill(p.processIdentifier, SIGKILL)
                            }
                        }
                    }
                }

                p.terminationHandler = { proc in
                    timer.cancel()
                    readGroup.notify(queue: ioQueue) {
                        guard box.takeFinished() else { return }
                        let (outD, errD, wasTimeout) = box.snapshot()
                        let outStr = String(data: outD, encoding: .utf8) ?? ""
                        var errStr = String(data: errD, encoding: .utf8) ?? ""
                        if wasTimeout && errStr.isEmpty {
                            errStr = "Timed out after \(Int(timeoutSeconds))s (may require interactive input)."
                        }
                        continuation.resume(returning: ProcessResult(
                            exitCode: wasTimeout ? 124 : proc.terminationStatus,
                            stdout: outStr,
                            stderr: errStr
                        ))
                    }
                }

                do {
                    try p.run()
                    try? outPipe.fileHandleForWriting.close()
                    try? errPipe.fileHandleForWriting.close()
                    timer.resume()
                } catch {
                    timer.cancel()
                    timer.resume()
                    try? outPipe.fileHandleForWriting.close()
                    try? errPipe.fileHandleForWriting.close()
                    if box.takeFinished() {
                        continuation.resume(returning: ProcessResult(exitCode: -1, stdout: "", stderr: error.localizedDescription))
                    }
                }
            }
        }
    }
}

// MARK: - ViewModel

@MainActor
final class SentinelViewModel: ObservableObject {
    @Published var state: SentinelState?
    @Published var offlineMessage: String?
    @Published var isStarting = false
    @Published var isRefreshing = false
    @Published var busyItemID: String?
    @Published var actionLog: ActionLogState?
    @Published var toast: (message: String, isError: Bool)?
    @Published var cloudExpanded = false
    @Published var selectedCloudTarget: CloudEnvironmentTarget = .cloudAgents
    @Published var cloudTokenName = "cloud-env"
    @Published var cloudTokens: [CloudTokenSummary] = []
    @Published var cloudTokensError: String?
    @Published var mintedToken: EphemeralCloudToken?
    @Published var isBusyCloud = false
    @Published var connectOnStartup = false
    @Published var showInDock = true
    @Published var connectHubExpanded = false
    @Published var connectMode: HubConnectMode = .cloud
    @Published var customHubURL = "https://"

    var onBadgeStateChanged: ((_ alertCount: Int, _ isSnoozed: Bool) -> Void)?
    var onDockVisibilityChanged: ((_ showInDock: Bool) -> Void)?

    private static let hideDockKey = "dev.agentscm.sentinel.hideInDock"
    private var pollTask: Task<Void, Never>?
    private var pendingRefresh = false
    private var pendingCheckHub = false
    private var lastNotifiedAlertIDs: Set<String> = []
    private var hasCompletedInitialLoad = false

    init() {
        showInDock = !UserDefaults.standard.bool(forKey: Self.hideDockKey)
        syncStartupStatus()
        refresh(checkHub: false)
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 10_000_000_000)
                guard !Task.isCancelled else { break }
                self?.refresh(checkHub: false)
            }
        }
    }

    deinit {
        pollTask?.cancel()
    }

    var agentscmBinary: URL {
        let exe = Bundle.main.executableURL ?? URL(fileURLWithPath: CommandLine.arguments[0])
        let sibling = exe.deletingLastPathComponent().appendingPathComponent("agentscm")
        if FileManager.default.isExecutableFile(atPath: sibling.path) {
            return sibling
        }
        for candidate in [
            "/Applications/AgentSCM.app/Contents/MacOS/agentscm",
            "/opt/homebrew/bin/agentscm",
            "/usr/local/bin/agentscm",
        ] {
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return URL(fileURLWithPath: candidate)
            }
        }
        return sibling
    }

    var workspaceHubs: [WorkspaceHubGroup] {
        guard let conns = state?.snapshot.connections else { return [] }
        var grouped: [String: [ConnectionEntry]] = [:]
        for c in conns where isSafeHubURL(c.hub) {
            grouped[c.hub, default: []].append(c)
        }
        return grouped.keys.sorted().map { origin in
            let entries = grouped[origin] ?? []
            let host = URL(string: origin)?.host ?? origin
            let unhealthy = entries.first { $0.health?.isHealthy != true }
            let needsSignIn = entries.contains { $0.health?.needsSignIn == true }
            return WorkspaceHubGroup(
                origin: origin,
                displayHost: host,
                repoCount: entries.count,
                primaryRoot: entries.first?.root,
                isHealthy: unhealthy == nil,
                needsSignIn: needsSignIn,
                healthDetail: unhealthy.map { $0.health?.label ?? "Status unknown" }
                    ?? (entries.first?.health?.label ?? "Connected")
            )
        }
    }

    var primaryHubURL: String {
        workspaceHubs.first?.origin ?? "https://app.agentscm.ai"
    }

    var primaryRepoRoot: String? {
        state?.snapshot.connections.first?.root
    }

    var alerts: [SentinelAlert] {
        guard let st = state else {
            if let msg = offlineMessage {
                return [SentinelAlert(
                    id: "offline",
                    isCritical: true,
                    title: "AgentSCM Offline",
                    detail: msg,
                    actionLabel: "Start & Retry",
                    action: { [weak self] in self?.startServiceAndRefresh() }
                )]
            }
            return []
        }

        var out: [SentinelAlert] = []

        if st.service?.running == false {
            out.append(SentinelAlert(
                id: "service-stopped",
                isCritical: true,
                title: "Local resident service stopped",
                detail: st.serviceError ?? "Start the background service to keep hooks live",
                actionLabel: "Start",
                action: { [weak self] in self?.startServiceAndRefresh() }
            ))
        }

        for hub in workspaceHubs where !hub.isHealthy {
            if hub.needsSignIn {
                out.append(SentinelAlert(
                    id: "hub-\(hub.origin)",
                    isCritical: true,
                    title: "\(hub.displayHost) needs sign-in",
                    detail: hub.healthDetail,
                    actionLabel: "Sign In",
                    action: { [weak self] in self?.signInToHub(hub.origin, itemID: "hub-\(hub.origin)") }
                ))
            } else {
                out.append(SentinelAlert(
                    id: "hub-\(hub.origin)",
                    isCritical: false,
                    title: "\(hub.displayHost): \(hub.healthDetail)",
                    detail: "Refresh to re-check Hub connection status.",
                    actionLabel: "Refresh",
                    action: { [weak self] in self?.refresh(checkHub: true) }
                ))
            }
        }

        for h in st.harnesses {
            if !h.manualAttention.isEmpty {
                let isCodex = h.agent == "codex"
                let first = h.manualAttention.first
                let detailText = first?.summary ?? first?.action ?? (isCodex ? "Run /hooks once in Codex to re-trust" : "Manual check required")
                out.append(SentinelAlert(
                    id: "attn-\(h.agent)",
                    isCritical: false,
                    title: "\(h.label) needs attention",
                    detail: detailText,
                    actionLabel: isCodex ? "Copy /hooks" : "Fix Now",
                    action: { [weak self] in
                        if isCodex {
                            self?.copyToClipboard("/hooks", label: "Copied /hooks — paste in Codex")
                        } else {
                            self?.wireHarness(h, itemID: "attn-\(h.agent)")
                        }
                    }
                ))
            } else if h.installed && !h.wired {
                out.append(SentinelAlert(
                    id: "unwired-\(h.agent)",
                    isCritical: false,
                    title: "\(h.label) not connected",
                    detail: "Detected on this Mac — wire hooks & MCP",
                    actionLabel: "Wire Now",
                    action: { [weak self] in self?.wireHarness(h, itemID: "unwired-\(h.agent)") }
                ))
            } else if !h.helperIssues.isEmpty {
                out.append(SentinelAlert(
                    id: "issue-\(h.agent)",
                    isCritical: false,
                    title: "\(h.label) helper drift",
                    detail: h.helperIssues.first ?? "Hooks or MCP config needs refresh",
                    actionLabel: "Repair",
                    action: { [weak self] in self?.wireHarness(h, itemID: "issue-\(h.agent)") }
                ))
            }
        }

        for repo in st.unmonitoredActivity.prefix(3) {
            let count = repo.dirtyPaths.count
            out.append(SentinelAlert(
                id: "dark-\(repo.root)",
                isCritical: true,
                title: "Unmonitored edits in \(repo.repository)",
                detail: "\(count) dirty \(count == 1 ? "file" : "files") outside an active session",
                actionLabel: "Open Hub",
                action: { [weak self] in self?.openURL(self?.primaryHubURL ?? "https://app.agentscm.ai") }
            ))
        }

        // Surface remaining actionReasons so header never says "Action Needed" with 0 alerts.
        for reason in st.actionReasons {
            switch reason {
            case "stale_mcp_proxies":
                out.append(SentinelAlert(
                    id: "reason-stale-mcp",
                    isCritical: false,
                    title: "Stale MCP proxy detected",
                    detail: "Restart your editor session or sync integrations",
                    actionLabel: "Sync All",
                    action: { [weak self] in self?.runRefreshAll() }
                ))
            case "resident_recovery_pending":
                out.append(SentinelAlert(
                    id: "reason-recovery",
                    isCritical: true,
                    title: "Service recovery pending",
                    detail: "A prior upgrade handoff needs service restart",
                    actionLabel: "Restart",
                    action: { [weak self] in self?.startServiceAndRefresh() }
                ))
            case "binding_mismatch", "capture_mismatch":
                out.append(SentinelAlert(
                    id: "reason-\(reason)",
                    isCritical: false,
                    title: reason == "binding_mismatch" ? "Repository binding mismatch" : "Capture mode mismatch",
                    detail: "Run Sync All to align local repo configuration",
                    actionLabel: "Sync All",
                    action: { [weak self] in self?.runRefreshAll() }
                ))
            default:
                break
            }
        }

        if st.connectionCount == 0 {
            out.append(SentinelAlert(
                id: "no-repos",
                isCritical: false,
                title: "No repositories connected",
                detail: "Connect a Workspace Hub or link a local repo",
                actionLabel: "Connect Repo",
                action: { [weak self] in self?.launchQuickstartInTerminal() }
            ))
        }

        return out
    }

    var healthyHarnessCount: Int { state?.harnesses.filter(\.isHealthy).count ?? 0 }
    var totalHarnessCount: Int { state?.harnesses.count ?? 0 }
    var autoUpdateEnabled: Bool { state?.service?.autoUpdate?.enabled ?? true }
    var isSnoozed: Bool { state?.snoozed ?? false }

    var snoozeRemainingText: String? {
        guard let until = state?.snoozedUntil, isSnoozed else { return nil }
        let rem = max(1, Int((Double(until) - Date().timeIntervalSince1970 + 59) / 60))
        return "\(rem)m left"
    }

    var heartbeatTitle: String {
        guard let st = state else {
            if isStarting { return "Starting…" }
            return offlineMessage == nil ? "Checking…" : "Offline"
        }
        if st.snoozed { return "Snoozed" }
        switch st.trafficLight {
        case "protected": return "Protected"
        case "unmonitored_activity": return "Unmonitored Activity"
        default: return "Action Needed"
        }
    }

    var heartbeatSubtitle: String {
        guard state != nil else { return offlineMessage ?? "Reading local health…" }
        let hubs = workspaceHubs.count
        let hubStr = "\(hubs) \(hubs == 1 ? "Hub" : "Hubs")"
        let hStr = "\(healthyHarnessCount)/\(totalHarnessCount) Harnesses Ready"
        return "\(hubStr) · \(hStr)"
    }

    // MARK: - Refresh (Coalesced, Never Drops Post-Mutation Checks)

    func refresh(checkHub: Bool) {
        if isRefreshing {
            pendingRefresh = true
            pendingCheckHub = pendingCheckHub || checkHub
            return
        }
        isRefreshing = true
        let bin = agentscmBinary
        Task {
            var args = ["--no-telemetry", "tray", "--status-json"]
            if checkHub { args.append("--check-hub") }
            let result = await ProcessRunner.run(executable: bin, arguments: args, timeoutSeconds: checkHub ? 22 : 15)
            self.applyStatusResult(result)
            self.isRefreshing = false
            if self.pendingRefresh {
                let nextHub = self.pendingCheckHub
                self.pendingRefresh = false
                self.pendingCheckHub = false
                self.refresh(checkHub: nextHub)
            }
        }
    }

    private func applyStatusResult(_ result: ProcessResult) {
        let data = result.stdout.data(using: .utf8) ?? Data()
        if result.exitCode == 0, let decoded = try? JSONDecoder().decode(SentinelState.self, from: data) {
            self.state = decoded
            self.offlineMessage = nil
            self.isStarting = false
        } else if let wrapper = try? JSONDecoder().decode(OfflineStatusPayload.self, from: data) {
            self.state = nil
            if wrapper.starting == true {
                self.isStarting = true
                self.offlineMessage = nil
            } else {
                self.isStarting = false
                self.offlineMessage = wrapper.message ?? "Local service unavailable"
            }
        } else {
            self.state = nil
            self.isStarting = false
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            self.offlineMessage = err.isEmpty ? "Could not read AgentSCM status (exit \(result.exitCode))" : err
        }

        let currentAlerts = self.alerts
        onBadgeStateChanged?(currentAlerts.count, isSnoozed)
        notifyNewAlertsIfNeeded(currentAlerts)
    }

    private func notifyNewAlertsIfNeeded(_ currentAlerts: [SentinelAlert]) {
        let currentIDs = Set(currentAlerts.map(\.id))
        defer {
            lastNotifiedAlertIDs = currentIDs
            hasCompletedInitialLoad = true
        }
        guard hasCompletedInitialLoad, !isSnoozed else { return }
        let newlyAppeared = currentAlerts.filter { !lastNotifiedAlertIDs.contains($0.id) }
        if let first = newlyAppeared.first {
            sendOSNotification(title: "AgentSCM", subtitle: first.title, body: first.detail)
        }
    }

    // MARK: - Actions

    func clearEphemeralSecrets() {
        mintedToken = nil
    }

    func startServiceAndRefresh() {
        busyItemID = "offline"
        let bin = agentscmBinary
        showToast("Starting local service…", isError: false)
        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: ["--no-telemetry", "client", "service", "start"], timeoutSeconds: 20)
            self.busyItemID = nil
            if res.exitCode == 0 {
                self.showToast("Service started ✓", isError: false)
            } else {
                let err = res.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
                self.showToast(err.isEmpty ? "Could not start service" : String(err.prefix(64)), isError: true)
            }
            self.refresh(checkHub: true)
        }
    }

    func wireHarness(_ harness: HarnessHealth, itemID: String) {
        guard let firstConn = state?.snapshot.connections.first else {
            launchQuickstartInTerminal()
            showToast("Connect a repository first to wire \(harness.label)", isError: false)
            return
        }
        busyItemID = itemID
        let bin = agentscmBinary
        var args = ["--no-telemetry", "client", "setup", "--agent", harness.agent, "--root", firstConn.root]
        if isSafeHubURL(firstConn.hub) {
            args.append(contentsOf: ["--hub", firstConn.hub])
        }
        let displayCmd = "agentscm " + args.filter { $0 != "--no-telemetry" }.joined(separator: " ")

        actionLog = ActionLogState(
            title: "Wiring \(harness.label)…",
            command: displayCmd,
            args: args,
            isRunning: true,
            succeeded: nil,
            output: ""
        )

        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: args, timeoutSeconds: 20)
            if res.exitCode == 0 {
                _ = await ProcessRunner.run(executable: bin, arguments: ["--no-telemetry", "update", "--refresh-only"], timeoutSeconds: 15)
            }
            let combined = [res.stdout, res.stderr]
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .joined(separator: "\n")
            self.busyItemID = nil
            let ok = res.exitCode == 0
            self.actionLog = ActionLogState(
                title: ok ? "Connected \(harness.label)" : "\(harness.label) setup exited (\(res.exitCode))",
                command: displayCmd,
                args: args,
                isRunning: false,
                succeeded: ok,
                output: combined.isEmpty ? (ok ? "Hooks & MCP wired cleanly." : "Needs interactive confirmation — click Open in Terminal.") : combined
            )
            self.refresh(checkHub: false)
        }
    }

    func signInToHub(_ origin: String, itemID: String) {
        guard isSafeHubURL(origin) else {
            showToast("Rejected invalid Hub URL", isError: true)
            return
        }
        busyItemID = itemID
        let bin = agentscmBinary
        let args = ["--no-telemetry", "hub", "login", "--hub", origin]
        let host = URL(string: origin)?.host ?? origin
        let displayCmd = "agentscm hub login --hub \(origin)"

        actionLog = ActionLogState(
            title: "Signing in to \(host)…",
            command: displayCmd,
            args: args,
            isRunning: true,
            succeeded: nil,
            output: "Finish sign-in in your browser window (waiting up to 3 minutes)…"
        )

        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: args, timeoutSeconds: 185)
            self.busyItemID = nil
            let ok = res.exitCode == 0
            let combined = [res.stdout, res.stderr]
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .joined(separator: "\n")
            self.actionLog = ActionLogState(
                title: ok ? "Signed in to \(host) ✓" : "Sign-in did not complete",
                command: displayCmd,
                args: args,
                isRunning: false,
                succeeded: ok,
                output: combined.isEmpty ? (ok ? "Credentials saved." : "Click Open in Terminal to retry.") : combined
            )
            self.refresh(checkHub: true)
        }
    }

    func connectSelectedHub() {
        switch connectMode {
        case .cloud:
            signInToHub("https://app.agentscm.ai", itemID: "connect-hub")
        case .localCe:
            launchCommandInTerminal(args: ["--no-telemetry", "quickstart", "--local"], title: "Starting Local CE Hub…")
        case .selfHosted:
            let trimmed = customHubURL.trimmingCharacters(in: .whitespacesAndNewlines)
            guard isSafeHubURL(trimmed) else {
                showToast("Enter a valid https:// or loopback http:// Hub URL", isError: true)
                return
            }
            signInToHub(trimmed, itemID: "connect-hub")
        }
        connectHubExpanded = false
    }

    func syncStartupStatus() {
        connectOnStartup = (SMAppService.mainApp.status == .enabled)
    }

    func toggleConnectOnStartup() {
        if connectOnStartup {
            do {
                try SMAppService.mainApp.unregister()
                connectOnStartup = false
                showToast("Connect on startup Off", isError: false)
            } catch {
                showToast("Could not disable login item", isError: true)
            }
        } else {
            do {
                try SMAppService.mainApp.register()
                let st = SMAppService.mainApp.status
                connectOnStartup = (st == .enabled)
                if st == .requiresApproval {
                    SMAppService.openSystemSettingsLoginItems()
                    showToast("Approve AgentSCM in Login Items", isError: false)
                } else {
                    showToast(connectOnStartup ? "Connect on startup On ✓" : "Could not enable login item", isError: !connectOnStartup)
                }
            } catch {
                SMAppService.openSystemSettingsLoginItems()
                showToast("Enable AgentSCM in System Settings → Login Items", isError: true)
            }
        }
    }

    func toggleShowInDock() {
        showInDock.toggle()
        UserDefaults.standard.set(!showInDock, forKey: Self.hideDockKey)
        onDockVisibilityChanged?(showInDock)
        showToast(showInDock ? "Showing in Dock" : "Menu bar only", isError: false)
    }

    func toggleSnooze() {
        let minutes = isSnoozed ? 0 : 30
        let bin = agentscmBinary
        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: ["--no-telemetry", "tray", "--snooze", "\(minutes)"], timeoutSeconds: 10)
            if res.exitCode == 0 {
                self.showToast(minutes == 0 ? "Alerts resumed ✓" : "Alerts snoozed for 30m", isError: false)
            } else {
                self.showToast("Could not update snooze state", isError: true)
            }
            self.refresh(checkHub: false)
        }
    }

    func toggleAutoUpdate() {
        let next = !autoUpdateEnabled
        let bin = agentscmBinary
        Task {
            let res = await ProcessRunner.run(
                executable: bin,
                arguments: ["--no-telemetry", "tray", "--set-auto-update", next ? "true" : "false"],
                timeoutSeconds: 10
            )
            if res.exitCode == 0 {
                self.showToast(next ? "Auto-update On" : "Auto-update Off", isError: false)
            } else {
                self.showToast("Could not update auto-update preference", isError: true)
            }
            self.refresh(checkHub: false)
        }
    }

    func runRefreshAll() {
        busyItemID = "sync-all"
        let bin = agentscmBinary
        let args = ["--no-telemetry", "update", "--refresh-only"]
        let cmd = "agentscm update --refresh-only"
        actionLog = ActionLogState(
            title: "Syncing all harnesses…",
            command: cmd,
            args: args,
            isRunning: true,
            succeeded: nil,
            output: ""
        )
        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: args, timeoutSeconds: 20)
            self.busyItemID = nil
            let ok = res.exitCode == 0
            let combined = [res.stdout, res.stderr]
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .joined(separator: "\n")
            self.actionLog = ActionLogState(
                title: ok ? "All harnesses synced ✓" : "Sync finished with warnings (\(res.exitCode))",
                command: cmd,
                args: args,
                isRunning: false,
                succeeded: ok,
                output: combined.isEmpty ? (ok ? "Hooks & MCP integrations are up to date." : "Check output in Terminal.") : combined
            )
            self.refresh(checkHub: true)
        }
    }

    func copyDoctorReport() {
        busyItemID = "doctor"
        let bin = agentscmBinary
        let args: [String]
        let cmd: String
        if let root = primaryRepoRoot {
            args = ["--no-telemetry", "client", "doctor", "--root", root]
            cmd = "agentscm client doctor --root \(root)"
        } else {
            args = ["--no-telemetry", "client", "status"]
            cmd = "agentscm client status"
        }
        actionLog = ActionLogState(
            title: "Running Doctor diagnostics…",
            command: cmd,
            args: args,
            isRunning: true,
            succeeded: nil,
            output: ""
        )
        Task {
            let res = await ProcessRunner.run(executable: bin, arguments: args, timeoutSeconds: 15)
            self.busyItemID = nil
            let ok = res.exitCode == 0
            let text = [res.stdout, res.stderr]
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .joined(separator: "\n")
            if !text.isEmpty {
                self.copyToClipboard(text, label: "Copied doctor diagnostics ✓")
            }
            self.actionLog = ActionLogState(
                title: ok ? "Doctor diagnostics (copied ✓)" : "Doctor reported issues (\(res.exitCode))",
                command: cmd,
                args: args,
                isRunning: false,
                succeeded: ok,
                output: text.isEmpty ? "No output." : text
            )
        }
    }

    // MARK: - Cloud Environments Tokens & Setup Scripts

    func loadCloudTokens() {
        let bin = agentscmBinary
        let hub = primaryHubURL
        isBusyCloud = true
        cloudTokensError = nil
        Task {
            let res = await ProcessRunner.run(
                executable: bin,
                arguments: ["--no-telemetry", "hub", "cloud-token", "list", "--hub", hub],
                timeoutSeconds: 15
            )
            self.isBusyCloud = false
            if res.exitCode == 0 {
                self.cloudTokens = Self.parseCloudTokenList(res.stdout)
                self.cloudTokensError = nil
            } else {
                self.cloudTokens = []
                let err = res.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
                self.cloudTokensError = err.isEmpty ? "Sign in to \(URL(string: hub)?.host ?? hub) to manage cloud tokens." : String(err.prefix(90))
            }
        }
    }

    func generateCloudToken() {
        let name = cloudTokenName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else {
            showToast("Enter a token name", isError: true)
            return
        }
        let bin = agentscmBinary
        let hub = primaryHubURL
        isBusyCloud = true
        cloudTokensError = nil
        Task {
            let res = await ProcessRunner.run(
                executable: bin,
                arguments: ["--no-telemetry", "hub", "cloud-token", "create", "--name", name, "--all-repos", "--hub", hub],
                timeoutSeconds: 15
            )
            self.isBusyCloud = false
            let secret = res.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
            if res.exitCode == 0 && !secret.isEmpty {
                self.mintedToken = EphemeralCloudToken(name: name, secret: secret, hub: hub)
                self.copyToClipboard(secret, label: "Token generated & copied ✓")
                self.loadCloudTokens()
            } else {
                let err = res.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
                let msg = err.isEmpty ? "Sign in to Hub to mint cloud tokens" : String(err.prefix(80))
                self.cloudTokensError = msg
                self.showToast(msg, isError: true)
            }
        }
    }

    func revokeCloudToken(_ id: String) {
        let bin = agentscmBinary
        let hub = primaryHubURL
        isBusyCloud = true
        Task {
            let res = await ProcessRunner.run(
                executable: bin,
                arguments: ["--no-telemetry", "hub", "cloud-token", "revoke", id, "--hub", hub],
                timeoutSeconds: 15
            )
            self.isBusyCloud = false
            if res.exitCode == 0 {
                self.showToast("Revoked \(id.prefix(8)) ✓", isError: false)
                self.loadCloudTokens()
            } else {
                self.showToast("Failed to revoke token", isError: true)
            }
        }
    }

    func cloudInstallScript(for target: CloudEnvironmentTarget, secret: String?) -> String {
        let hub = mintedToken?.hub ?? primaryHubURL
        let tokenVal = secret ?? "<paste-AGENTSCM_CLOUD_TOKEN>"
        switch target {
        case .cloudAgents:
            return """
            export AGENTSCM_CLOUD_TOKEN='\(tokenVal)'
            agentscm cloud hook-snippet --hub '\(hub)' --agent claude
            """
        case .codespaces:
            return """
            # Add AGENTSCM_CLOUD_TOKEN to GitHub Codespaces Secrets, then in postStartCommand:
            curl -fsSL https://agentscm.ai/install.sh | sh && agentscm cloud init --hub '\(hub)' --require-token
            """
        case .sshRemote:
            return """
            export AGENTSCM_CLOUD_TOKEN='\(tokenVal)'
            curl -fsSL https://agentscm.ai/install.sh | sh && agentscm cloud init --hub '\(hub)'
            """
        case .devpod:
            return """
            export AGENTSCM_CLOUD_TOKEN='\(tokenVal)'
            curl -fsSL https://agentscm.ai/install.sh | sh && agentscm cloud init --hub '\(hub)' --agent auto
            """
        }
    }

    // MARK: - Terminal, Clipboard, URL & Notifications

    func launchQuickstartInTerminal() {
        launchCommandInTerminal(args: ["--no-telemetry", "quickstart"], title: "Opening Quickstart in Terminal…")
    }

    func launchCommandInTerminal(args: [String], title: String = "Opening in Terminal…") {
        let bin = agentscmBinary.path
        let escaped = ([bin] + args).map { "'" + $0.replacingOccurrences(of: "'", with: "'\\''") + "'" }.joined(separator: " ")
        let displayCmd = "agentscm " + args.filter { $0 != "--no-telemetry" }.joined(separator: " ")

        Task {
            let res = await ProcessRunner.run(
                executable: URL(fileURLWithPath: "/usr/bin/osascript"),
                arguments: [
                    "-e", "on run argv",
                    "-e", "tell application \"Terminal\"",
                    "-e", "activate",
                    "-e", "do script item 1 of argv",
                    "-e", "end tell",
                    "-e", "end run",
                    "--", escaped,
                ],
                timeoutSeconds: 10
            )
            if res.exitCode == 0 {
                self.showToast(title, isError: false)
            } else if res.stderr.contains("-1743") {
                self.copyToClipboard(displayCmd, label: "Allow Terminal automation (command copied)")
            } else {
                self.copyToClipboard(displayCmd, label: "Copied CLI command ✓")
            }
        }
    }

    func copyToClipboard(_ text: String, label: String) {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        showToast(label, isError: false)
    }

    func openURL(_ raw: String) {
        guard isSafeHubURL(raw), let url = URL(string: raw) else { return }
        NSWorkspace.shared.open(url)
    }

    func sendOSNotification(title: String, subtitle: String, body: String) {
        guard Bundle.main.bundleIdentifier != nil else { return }
        Task {
            let center = UNUserNotificationCenter.current()
            let granted = (try? await center.requestAuthorization(options: [.alert, .sound, .badge])) ?? false
            guard granted else { return }
            let content = UNMutableNotificationContent()
            content.title = title
            content.subtitle = subtitle
            content.body = body
            content.sound = .default
            let req = UNNotificationRequest(
                identifier: "dev.agentscm.\(UUID().uuidString)",
                content: content,
                trigger: nil
            )
            try? await center.add(req)
        }
    }

    func showToast(_ message: String, isError: Bool) {
        toast = (message, isError)
        Task {
            try? await Task.sleep(nanoseconds: 2_800_000_000)
            if self.toast?.message == message {
                self.toast = nil
            }
        }
    }

    func isSafeHubURL(_ raw: String) -> Bool {
        guard !raw.isEmpty,
              raw.count <= 2048,
              !raw.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.contains($0) || CharacterSet.controlCharacters.contains($0) }),
              let u = URL(string: raw),
              let scheme = u.scheme?.lowercased(),
              let host = u.host,
              !host.isEmpty,
              u.user == nil,
              u.password == nil,
              u.query == nil,
              u.fragment == nil
        else {
            return false
        }
        if scheme == "https" { return true }
        if scheme == "http" && (host == "127.0.0.1" || host == "::1") { return true }
        return false
    }

    nonisolated static func parseCloudTokenList(_ raw: String) -> [CloudTokenSummary] {
        if let data = raw.data(using: .utf8),
           let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            return arr.compactMap { item in
                guard let id = item["id"] as? String else { return nil }
                let name = (item["name"] as? String) ?? id
                let scope = (item["all_repos"] as? Bool == true) ? "All repos" : "Scoped"
                return CloudTokenSummary(id: id, name: name, detail: scope)
            }
        }
        return raw.split(separator: "\n").compactMap { line in
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty, !trimmed.lowercased().hasPrefix("id") else { return nil }
            let cols = trimmed.split(separator: "\t").map(String.init)
            if cols.count >= 2 {
                return CloudTokenSummary(id: cols[0], name: cols[1], detail: cols.dropFirst(2).joined(separator: " · "))
            }
            let parts = trimmed.split(whereSeparator: \.isWhitespace).map(String.init)
            guard parts.count >= 2 else { return nil }
            return CloudTokenSummary(id: parts[0], name: parts[1], detail: parts.dropFirst(2).joined(separator: " "))
        }
    }
}

// MARK: - Real Brand & Installed App Icon Resolver

@MainActor
enum BrandIconResolver {
    private static let appNames: [String: [String]] = [
        "claude": ["Claude.app"],
        "codex": ["Codex.app", "ChatGPT.app"],
        "cursor": ["Cursor.app"],
        "antigravity": ["Antigravity.app"],
        "copilot": ["Visual Studio Code.app", "Visual Studio Code 2.app"],
        "gemini": ["Gemini.app"],
        "windsurf": ["Windsurf.app"],
        "vscode": ["Visual Studio Code.app", "Visual Studio Code 2.app"],
    ]

    private static let bundleIDs: [String: [String]] = [
        "claude": ["com.anthropic.claudefordesktop"],
        "codex": ["com.openai.codex", "com.openai.chat"],
        "antigravity": ["com.google.antigravity", "dev.antigravity.app"],
        "copilot": ["com.microsoft.VSCode"],
        "gemini": ["com.google.GeminiMacOS", "com.google.gemini"],
        "windsurf": ["com.exafunction.windsurf"],
        "vscode": ["com.microsoft.VSCode"],
    ]

    private static var cache: [String: NSImage] = [:]

    static func installedAppIcon(for agent: String) -> NSImage? {
        if let hit = cache[agent] { return hit }

        let homeApps = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Applications").path
        for name in appNames[agent] ?? [] {
            for dir in ["/Applications", homeApps] {
                let full = "\(dir)/\(name)"
                if FileManager.default.fileExists(atPath: full) {
                    let img = NSWorkspace.shared.icon(forFile: full)
                    cache[agent] = img
                    return img
                }
            }
        }
        for bid in bundleIDs[agent] ?? [] {
            if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bid) {
                let img = NSWorkspace.shared.icon(forFile: url.path)
                cache[agent] = img
                return img
            }
        }
        return nil
    }

    static func agentSCMAppIcon() -> NSImage? {
        if let hit = cache["__agentscm__"] { return hit }
        if let img = NSImage(named: "AppIcon") {
            cache["__agentscm__"] = img
            return img
        }
        for name in ["AppIcon", "AgentSCM"] {
            if let url = Bundle.main.url(forResource: name, withExtension: "icns"),
               let img = NSImage(contentsOf: url) {
                cache["__agentscm__"] = img
                return img
            }
        }
        return nil
    }

    static func agentSCMTemplateMark() -> NSImage? {
        if let hit = cache["__agentscm_mark__"] { return hit }
        if let url = Bundle.main.url(forResource: "MenuBarIcon@2x", withExtension: "png")
            ?? Bundle.main.url(forResource: "MenuBarIcon", withExtension: "png"),
           let img = NSImage(contentsOf: url) {
            img.isTemplate = true
            cache["__agentscm_mark__"] = img
            return img
        }
        return nil
    }
}

struct AgentBrandBadge: View {
    let agent: String
    let isHealthy: Bool
    let isBusy: Bool
    let theme: TwilightTheme

    var body: some View {
        ZStack {
            if isBusy {
                Circle()
                    .fill(theme.sunken)
                    .frame(width: 32, height: 32)
                ProgressView().controlSize(.mini)
            } else if let appIcon = BrandIconResolver.installedAppIcon(for: agent) {
                Image(nsImage: appIcon)
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 32, height: 32)
                    .opacity(isHealthy ? 1.0 : 0.85)
            } else {
                ZStack {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(isHealthy ? theme.sunken : theme.warnSoft)
                        .frame(width: 30, height: 30)
                    fallbackMark
                        .foregroundStyle(isHealthy ? theme.text2 : theme.warn)
                }
            }
        }
        .frame(width: 32, height: 32)
        .overlay(alignment: .bottomTrailing) {
            if !isHealthy && !isBusy {
                Circle()
                    .fill(theme.warnFill)
                    .frame(width: 10, height: 10)
                    .overlay(Circle().strokeBorder(theme.surface, lineWidth: 1.5))
            }
        }
    }

    @ViewBuilder
    private var fallbackMark: some View {
        switch agent {
        case "claude":
            Image(systemName: "sun.max.fill").font(.system(size: 14, weight: .semibold))
        case "codex":
            Image(systemName: "hexagon.fill")
                .font(.system(size: 14, weight: .semibold))
                .overlay(
                    Image(systemName: "chevron.left.forwardslash.chevron.right")
                        .font(.system(size: 7, weight: .bold))
                        .foregroundStyle(theme.surface)
                )
        case "gemini":
            Image(systemName: "sparkle").font(.system(size: 14, weight: .bold))
        case "cursor":
            Image(systemName: "cube.fill").font(.system(size: 14, weight: .semibold))
        default:
            Text(String(agent.prefix(2)).uppercased())
                .font(.system(size: 10, weight: .bold, design: .rounded))
        }
    }
}

// MARK: - CE Hub UI Twilight Popover View

struct TwilightSentinelPopover: View {
    @Environment(\.colorScheme) private var colorScheme
    @ObservedObject var vm: SentinelViewModel

    private var t: TwilightTheme { TwilightTheme(dark: colorScheme == .dark) }

    var body: some View {
        let targetHeight = min(640, max(520, (NSScreen.main?.visibleFrame.height ?? 800) * 0.78))

        VStack(spacing: 0) {
            twilightHeader

            ScrollView(.vertical, showsIndicators: true) {
                VStack(spacing: 14) {
                    if let toast = vm.toast {
                        HStack(spacing: 8) {
                            Image(systemName: toast.isError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill")
                                .foregroundStyle(toast.isError ? t.coral : t.okFill)
                            Text(toast.message)
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(t.text)
                                .lineLimit(2)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                        .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(toast.isError ? t.coralSoft : t.okSoft))
                        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder((toast.isError ? t.coral : t.okFill).opacity(0.3), lineWidth: 1))
                    }

                    quickActionsBar

                    if vm.isSnoozed {
                        snoozedBanner
                    }

                    if let log = vm.actionLog {
                        actionLogCard(log)
                    }

                    if !vm.alerts.isEmpty {
                        alertsSection
                    }

                    workspaceHubsSection
                    harnessesSection
                    cloudEnvironmentsSection
                    preferencesCard
                }
                .padding(16)
            }
            .background(t.canvas)

            footerBar
        }
        .frame(width: 404, height: targetHeight)
        .background(t.canvas)
    }

    // MARK: Deep-Violet Twilight Header

    private var twilightHeader: some View {
        let statusColor: Color = {
            guard let st = vm.state else { return t.frameDim }
            if st.snoozed { return t.brand }
            switch st.trafficLight {
            case "protected": return t.okFill
            case "unmonitored_activity": return t.coral
            default: return t.warnFill
            }
        }()

        return HStack(spacing: 14) {
            ZStack(alignment: .bottomTrailing) {
                if let appIcon = BrandIconResolver.agentSCMAppIcon() {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .aspectRatio(contentMode: .fit)
                        .frame(width: 42, height: 42)
                } else {
                    Circle().fill(t.frame2).frame(width: 42, height: 42)
                }
                Circle()
                    .fill(statusColor)
                    .frame(width: 12, height: 12)
                    .overlay(Circle().strokeBorder(t.frame, lineWidth: 2))
                    .offset(x: -1, y: -1)
            }

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text(vm.heartbeatTitle)
                        .font(.system(size: 16, weight: .bold))
                        .foregroundStyle(t.frameInk)
                    if let rem = vm.snoozeRemainingText {
                        Text(rem)
                            .font(.system(size: 10, weight: .bold))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Capsule().fill(t.brandFill.opacity(0.65)))
                            .foregroundStyle(t.onBrand)
                    }
                }
                Text(vm.heartbeatSubtitle)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(t.frameDim)
                    .lineLimit(1)
            }

            Spacer()

            Button {
                vm.refresh(checkHub: true)
                vm.showToast("Checking Hub & harnesses…", isError: false)
            } label: {
                ZStack {
                    Circle()
                        .fill(t.frame2)
                        .frame(width: 34, height: 34)
                        .overlay(Circle().strokeBorder(t.frameLine, lineWidth: 1))
                    if vm.isRefreshing {
                        ProgressView().controlSize(.small).tint(t.frameInk)
                    } else {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(t.frameInk)
                    }
                }
            }
            .buttonStyle(.plain)
            .help("Run live Hub & harness health check")
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 16)
        .background(LinearGradient(colors: [t.frame, t.frame2], startPoint: .topLeading, endPoint: .bottomTrailing))
        .overlay(alignment: .bottom) {
            Rectangle().fill(t.frameLine).frame(height: 1)
        }
    }

    // MARK: Quick Controls Row

    private var quickActionsBar: some View {
        HStack(spacing: 10) {
            quickPill(
                title: vm.isSnoozed ? "Unsnooze" : "Snooze",
                icon: vm.isSnoozed ? "bell.fill" : "moon.fill",
                active: vm.isSnoozed
            ) { vm.toggleSnooze() }

            quickPill(
                title: "Sync All",
                icon: "wrench.and.screwdriver.fill",
                active: vm.busyItemID == "sync-all"
            ) { vm.runRefreshAll() }

            quickPill(
                title: "Doctor",
                icon: "stethoscope",
                active: false
            ) { vm.copyDoctorReport() }
        }
    }

    private func quickPill(title: String, icon: String, active: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(spacing: 6) {
                ZStack {
                    Circle()
                        .fill(active ? t.brandFill : t.sunken)
                        .frame(width: 32, height: 32)
                    Image(systemName: icon)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(active ? t.onBrand : t.text2)
                }
                Text(title)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(t.text2)
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 10)
        }
        .buttonStyle(HoverCardButtonStyle(theme: t, cornerRadius: 16, borderColor: active ? t.brand.opacity(0.45) : nil))
    }

    private var snoozedBanner: some View {
        HStack(spacing: 10) {
            Image(systemName: "moon.zzz.fill").foregroundStyle(t.brand)
            VStack(alignment: .leading, spacing: 1) {
                Text("Alerts snoozed\(vm.snoozeRemainingText.map { " (\($0))" } ?? "")")
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(t.text)
                Text("Notifications are muted until you resume")
                    .font(.system(size: 11))
                    .foregroundStyle(t.text2)
            }
            Spacer()
            Button {
                vm.toggleSnooze()
            } label: {
                Text("Unsnooze")
                    .font(.system(size: 11.5, weight: .semibold))
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
            }
            .buttonStyle(PillActionButtonStyle(fill: t.brandFill, foreground: t.onBrand))
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.brandSoft))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.brand.opacity(0.3), lineWidth: 1))
    }

    // MARK: Live CLI Action Card (No Nested ScrollView)

    private func actionLogCard(_ log: ActionLogState) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if log.isRunning {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: log.succeeded == true ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                        .foregroundStyle(log.succeeded == true ? t.okFill : t.coral)
                        .font(.system(size: 13, weight: .semibold))
                }
                Text(log.title)
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(t.text)
                Spacer()
                Button {
                    vm.actionLog = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(t.text3)
                        .padding(4)
                }
                .buttonStyle(.plain)
            }

            Text(log.command)
                .font(.system(size: 10.5, design: .monospaced))
                .foregroundStyle(t.text2)
                .lineLimit(2)
                .textSelection(.enabled)
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 8).fill(t.sunken))

            if !log.output.isEmpty {
                let preview = log.output.split(separator: "\n").prefix(6).joined(separator: "\n")
                Text(preview)
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(t.text2)
                    .lineLimit(6)
                    .textSelection(.enabled)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 6)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 8).fill(t.sunken))
            }

            HStack(spacing: 8) {
                Button {
                    vm.launchCommandInTerminal(args: log.args)
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "terminal")
                        Text("Open in Terminal")
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                }
                .buttonStyle(PillActionButtonStyle(fill: t.sunken, foreground: t.text))

                Button {
                    vm.copyToClipboard(log.output.isEmpty ? log.command : log.output, label: "Copied output ✓")
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "doc.on.doc")
                        Text("Copy")
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                }
                .buttonStyle(PillActionButtonStyle(fill: t.sunken, foreground: t.text2))

                Spacer()
            }
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.surface))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.brand.opacity(0.35), lineWidth: 1))
    }

    // MARK: Needs Attention (Pastel Rose Surface + Explicit Action Button)

    private var alertsSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.system(size: 12, weight: .bold))
                    .foregroundStyle(t.coral)
                Text("NEEDS ATTENTION")
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.5)
                    .foregroundStyle(t.coral)
                Spacer()
                Text("\(vm.alerts.count)")
                    .font(.system(size: 11, weight: .bold))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(t.coralSoft))
                    .foregroundStyle(t.coral)
            }

            VStack(spacing: 8) {
                ForEach(vm.alerts) { alert in
                    let isBusy = vm.busyItemID == alert.id

                    HStack(spacing: 12) {
                        RoundedRectangle(cornerRadius: 2, style: .continuous)
                            .fill(t.coralFill)
                            .frame(width: 3.5, height: 34)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(alert.title)
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(t.text)
                                .lineLimit(1)
                            Text(alert.detail)
                                .font(.system(size: 11.5))
                                .foregroundStyle(t.text2)
                                .lineLimit(2)
                        }
                        Spacer(minLength: 4)
                        Button(action: alert.action) {
                            HStack(spacing: 5) {
                                if isBusy {
                                    ProgressView().controlSize(.mini).tint(t.onCoral)
                                }
                                Text(isBusy ? "Running…" : alert.actionLabel)
                                    .font(.system(size: 11.5, weight: .semibold))
                            }
                            .padding(.horizontal, 11)
                            .padding(.vertical, 6)
                        }
                        .buttonStyle(PillActionButtonStyle(fill: t.coralFill, foreground: t.onCoral))
                        .disabled(isBusy)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 12)
                    .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.coralSoft))
                    .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.coral.opacity(0.28), lineWidth: 1))
                }
            }
        }
    }

    // MARK: Workspace Hubs Connected (+ 3-Mode Connect Drawer)

    private var workspaceHubsSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Image(systemName: "globe")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(t.text3)
                Text("WORKSPACE HUBS")
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.5)
                    .foregroundStyle(t.text3)
                Spacer()
                Button {
                    withAnimation(.spring(response: 0.25, dampingFraction: 0.85)) {
                        vm.connectHubExpanded.toggle()
                    }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: vm.connectHubExpanded ? "xmark" : "plus")
                        Text(vm.connectHubExpanded ? "Close" : "Connect Hub")
                    }
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(t.brand)
                }
                .buttonStyle(.plain)
            }

            if vm.connectHubExpanded {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text("Hub type")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(t.text2)
                        Spacer()
                        Picker("", selection: $vm.connectMode) {
                            ForEach(HubConnectMode.allCases) { mode in
                                Text(mode.rawValue).tag(mode)
                            }
                        }
                        .labelsHidden()
                        .pickerStyle(.menu)
                        .controlSize(.small)
                    }

                    Text(vm.connectMode.subtitle)
                        .font(.system(size: 11))
                        .foregroundStyle(t.text3)

                    if vm.connectMode == .selfHosted {
                        TextField("https://hub.yourcompany.com", text: $vm.customHubURL)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12))
                    }

                    HStack {
                        Spacer()
                        Button {
                            vm.connectSelectedHub()
                        } label: {
                            Text(vm.connectMode == .localCe ? "Start Local Hub" : "Connect")
                                .font(.system(size: 12, weight: .semibold))
                                .padding(.horizontal, 14)
                                .padding(.vertical, 6)
                        }
                        .buttonStyle(PillActionButtonStyle(fill: t.brandFill, foreground: t.onBrand))
                    }
                }
                .padding(12)
                .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.surface))
                .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.brand.opacity(0.35), lineWidth: 1))
            }

            VStack(spacing: 8) {
                if vm.workspaceHubs.isEmpty {
                    HStack(spacing: 12) {
                        ZStack {
                            Circle().fill(t.sunken).frame(width: 34, height: 34)
                            Image(systemName: "network.slash").foregroundStyle(t.text3)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text("No Workspace Hubs connected")
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(t.text)
                            Text("Click + Connect Hub to link Cloud, Local CE, or Self-Hosted")
                                .font(.system(size: 11.5))
                                .foregroundStyle(t.text2)
                        }
                        Spacer()
                    }
                    .padding(14)
                    .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.surface))
                    .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.rule, lineWidth: 1))
                } else {
                    ForEach(vm.workspaceHubs) { hub in
                        Button {
                            if hub.needsSignIn {
                                vm.signInToHub(hub.origin, itemID: "hub-\(hub.origin)")
                            } else if hub.isHealthy {
                                vm.openURL(hub.origin)
                            } else {
                                vm.refresh(checkHub: true)
                            }
                        } label: {
                            HStack(spacing: 12) {
                                ZStack {
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .fill(hub.isHealthy ? t.sunken : t.coralSoft)
                                        .frame(width: 34, height: 34)
                                    if hub.isHealthy, let mark = BrandIconResolver.agentSCMTemplateMark() {
                                        Image(nsImage: mark)
                                            .resizable()
                                            .renderingMode(.template)
                                            .aspectRatio(contentMode: .fit)
                                            .frame(width: 17, height: 17)
                                            .foregroundStyle(t.text2)
                                    } else {
                                        Image(systemName: hub.isHealthy ? "globe" : "exclamationmark.triangle.fill")
                                            .font(.system(size: 14, weight: .semibold))
                                            .foregroundStyle(hub.isHealthy ? t.text2 : t.coral)
                                    }
                                }
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(hub.displayHost)
                                        .font(.system(size: 13.5, weight: .semibold))
                                        .foregroundStyle(t.text)
                                        .lineLimit(1)
                                    HStack(spacing: 6) {
                                        Circle()
                                            .fill(hub.isHealthy ? t.okFill : t.coral)
                                            .frame(width: 6, height: 6)
                                        Text("\(hub.repoCount) \(hub.repoCount == 1 ? "repo" : "repos") · \(hub.healthDetail)")
                                            .font(.system(size: 11.5))
                                            .foregroundStyle(t.text2)
                                    }
                                }
                                Spacer()
                                HStack(spacing: 4) {
                                    Text(hub.needsSignIn ? "Sign In" : (hub.isHealthy ? "Open" : "Refresh"))
                                        .font(.system(size: 11.5, weight: .semibold))
                                    Image(systemName: "arrow.up.right")
                                        .font(.system(size: 10, weight: .bold))
                                }
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .background(Capsule().fill(t.sunken))
                                .foregroundStyle(t.text)
                            }
                            .padding(12)
                        }
                        .buttonStyle(HoverCardButtonStyle(theme: t, cornerRadius: 16))
                    }
                }
            }
        }
    }

    // MARK: Harness Connections (2-Column Cards)

    private var harnessesSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Image(systemName: "cpu")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(t.text3)
                Text("HARNESS CONNECTIONS")
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.5)
                    .foregroundStyle(t.text3)
                Spacer()
                Text("\(vm.healthyHarnessCount)/\(vm.totalHarnessCount) Healthy")
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(t.text2)
            }

            let harnesses = vm.state?.harnesses ?? []
            if harnesses.isEmpty {
                Text("No local coding harnesses detected yet")
                    .font(.system(size: 12.5))
                    .foregroundStyle(t.text2)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.surface))
                    .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.rule, lineWidth: 1))
            } else {
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 10), GridItem(.flexible(), spacing: 10)], spacing: 10) {
                    ForEach(harnesses) { h in
                        let isBusy = vm.busyItemID == "harness-\(h.agent)"
                        Button {
                            if h.isHealthy {
                                vm.showToast("\(h.label) hooks & MCP are healthy ✓", isError: false)
                            } else if h.agent == "codex" && !h.manualAttention.isEmpty {
                                vm.copyToClipboard("/hooks", label: "Copied /hooks — paste in Codex")
                            } else {
                                vm.wireHarness(h, itemID: "harness-\(h.agent)")
                            }
                        } label: {
                            HStack(spacing: 10) {
                                AgentBrandBadge(agent: h.agent, isHealthy: h.isHealthy, isBusy: isBusy, theme: t)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(h.label)
                                        .font(.system(size: 12.5, weight: .semibold))
                                        .foregroundStyle(t.text)
                                        .lineLimit(1)
                                        .minimumScaleFactor(0.88)
                                    HStack(spacing: 4) {
                                        Circle()
                                            .fill(h.isHealthy ? t.okFill : t.warnFill)
                                            .frame(width: 6, height: 6)
                                        Text(isBusy ? "Wiring…" : (h.isHealthy ? "Healthy" : "Click to wire"))
                                            .font(.system(size: 10.5, weight: .medium))
                                            .foregroundStyle(h.isHealthy ? t.text2 : t.warn)
                                            .lineLimit(1)
                                    }
                                }
                                Spacer(minLength: 0)
                            }
                            .padding(11)
                        }
                        .buttonStyle(HoverCardButtonStyle(theme: t, cornerRadius: 16, borderColor: h.isHealthy ? nil : t.warnFill.opacity(0.45)))
                        .disabled(isBusy)
                    }
                }
            }
        }
    }

    // MARK: Cloud Environments (Tokens + One-Time Copy Handoff + Setup Scripts)

    private var cloudEnvironmentsSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            Button {
                withAnimation(.spring(response: 0.28, dampingFraction: 0.85)) {
                    vm.cloudExpanded.toggle()
                }
                if vm.cloudExpanded {
                    vm.loadCloudTokens()
                }
            } label: {
                HStack(spacing: 12) {
                    ZStack {
                        Circle().fill(t.sunken).frame(width: 34, height: 34)
                        Image(systemName: "cloud")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(t.text2)
                    }
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Cloud Environments")
                            .font(.system(size: 13.5, weight: .semibold))
                            .foregroundStyle(t.text)
                        Text("Tokens & setup for Cloud Agents, Codespaces, SSH & DevPod")
                            .font(.system(size: 11))
                            .foregroundStyle(t.text2)
                    }
                    Spacer()
                    Image(systemName: vm.cloudExpanded ? "chevron.up" : "chevron.down")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(t.text3)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if vm.cloudExpanded {
                Rectangle().fill(t.rule).frame(height: 1)

                HStack(spacing: 8) {
                    TextField("Token name (e.g. codespaces)", text: $vm.cloudTokenName)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12))
                    Button {
                        vm.generateCloudToken()
                    } label: {
                        Text(vm.isBusyCloud ? "Minting…" : "Generate")
                            .font(.system(size: 12, weight: .semibold))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 6)
                    }
                    .buttonStyle(PillActionButtonStyle(fill: t.brandFill, foreground: t.onBrand))
                    .disabled(vm.isBusyCloud)
                }

                // Ephemeral one-time token handoff card (cleared on popover close, never saved to disk)
                if let tok = vm.mintedToken {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Image(systemName: "checkmark.seal.fill").foregroundStyle(t.okFill)
                            Text("Token ready: \(tok.name)")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(t.text)
                            Spacer()
                            Button("Done") { vm.mintedToken = nil }
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(t.text3)
                                .buttonStyle(.plain)
                        }
                        Text(tok.maskedPreview)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(t.text2)
                        HStack(spacing: 8) {
                            Button {
                                vm.copyToClipboard(tok.secret, label: "Copied raw token ✓")
                            } label: {
                                Text("Copy Token")
                                    .font(.system(size: 11.5, weight: .semibold))
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 6)
                            }
                            .buttonStyle(PillActionButtonStyle(fill: t.brandFill, foreground: t.onBrand))

                            Button {
                                vm.copyToClipboard("export AGENTSCM_CLOUD_TOKEN='\(tok.secret)'", label: "Copied export AGENTSCM_CLOUD_TOKEN ✓")
                            } label: {
                                Text("Copy Env Var")
                                    .font(.system(size: 11.5, weight: .semibold))
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 6)
                            }
                            .buttonStyle(PillActionButtonStyle(fill: t.surface, foreground: t.text))

                            Spacer()
                        }
                    }
                    .padding(10)
                    .background(RoundedRectangle(cornerRadius: 12).fill(t.okSoft))
                    .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(t.okFill.opacity(0.35), lineWidth: 1))
                }

                if let err = vm.cloudTokensError {
                    Text(err)
                        .font(.system(size: 11))
                        .foregroundStyle(t.coral)
                }

                if !vm.cloudTokens.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("ACTIVE CLOUD TOKENS")
                            .font(.system(size: 10, weight: .bold))
                            .tracking(0.5)
                            .foregroundStyle(t.text3)
                        ForEach(vm.cloudTokens.prefix(4)) { tok in
                            HStack {
                                Image(systemName: "key.fill")
                                    .font(.system(size: 10))
                                    .foregroundStyle(t.text3)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(tok.name)
                                        .font(.system(size: 12, weight: .medium))
                                        .foregroundStyle(t.text)
                                        .lineLimit(1)
                                    if !tok.detail.isEmpty {
                                        Text(tok.detail)
                                            .font(.system(size: 10))
                                            .foregroundStyle(t.text3)
                                            .lineLimit(1)
                                    }
                                }
                                Spacer()
                                Button {
                                    vm.revokeCloudToken(tok.id)
                                } label: {
                                    Text("Revoke")
                                        .font(.system(size: 11, weight: .semibold))
                                        .padding(.horizontal, 10)
                                        .padding(.vertical, 4)
                                }
                                .buttonStyle(PillActionButtonStyle(fill: t.coralSoft, foreground: t.coral))
                            }
                            .padding(.horizontal, 10)
                            .padding(.vertical, 6)
                            .background(RoundedRectangle(cornerRadius: 10).fill(t.sunken))
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 8) {
                    Text("SETUP SCRIPT")
                        .font(.system(size: 10, weight: .bold))
                        .tracking(0.5)
                        .foregroundStyle(t.text3)
                    Picker("", selection: $vm.selectedCloudTarget) {
                        ForEach(CloudEnvironmentTarget.allCases) { target in
                            Text(target.rawValue).tag(target)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .controlSize(.small)

                    Button {
                        vm.copyToClipboard(
                            vm.cloudInstallScript(for: vm.selectedCloudTarget, secret: vm.mintedToken?.secret),
                            label: "Copied \(vm.selectedCloudTarget.rawValue) setup script ✓"
                        )
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "doc.on.doc.fill")
                                .font(.system(size: 12))
                                .foregroundStyle(t.brand)
                            Text("Copy \(vm.selectedCloudTarget.rawValue) Setup Script")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(t.text)
                            Spacer()
                            Image(systemName: "chevron.right")
                                .font(.system(size: 10, weight: .bold))
                                .foregroundStyle(t.text3)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 9)
                        .background(RoundedRectangle(cornerRadius: 12).fill(t.sunken))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 18, style: .continuous).fill(t.surface))
        .overlay(RoundedRectangle(cornerRadius: 18, style: .continuous).strokeBorder(t.rule, lineWidth: 1))
    }

    // MARK: Preferences Card

    private var preferencesCard: some View {
        VStack(spacing: 0) {
            HStack {
                Text("Show in Dock")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(t.text)
                Spacer()
                Toggle("", isOn: Binding(
                    get: { vm.showInDock },
                    set: { _ in vm.toggleShowInDock() }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
                .tint(t.brandFill)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)

            Rectangle().fill(t.rule).frame(height: 1)

            HStack {
                Text("Connect on startup")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(t.text)
                Spacer()
                Toggle("", isOn: Binding(
                    get: { vm.connectOnStartup },
                    set: { _ in vm.toggleConnectOnStartup() }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
                .tint(t.brandFill)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)

            Rectangle().fill(t.rule).frame(height: 1)

            HStack {
                Text("Auto-update CLI")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(t.text)
                Spacer()
                Toggle("", isOn: Binding(
                    get: { vm.autoUpdateEnabled },
                    set: { _ in vm.toggleAutoUpdate() }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
                .tint(t.brandFill)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
        }
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(t.surface))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(t.rule, lineWidth: 1))
    }

    // MARK: Minimal Footer

    private var footerBar: some View {
        HStack {
            Text("AgentSCM")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(t.text3)
            Spacer()
            Button {
                NSApplication.shared.terminate(nil)
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "power").font(.system(size: 10.5, weight: .semibold))
                    Text("Quit").font(.system(size: 11.5, weight: .semibold))
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
            }
            .buttonStyle(PillActionButtonStyle(fill: t.sunken, foreground: t.text2))
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(t.surface)
        .overlay(alignment: .top) {
            Rectangle().fill(t.rule).frame(height: 1)
        }
    }
}

// MARK: - Native AppKit NSStatusItem + NSPopover Host (Stays Permanently .accessory)

@MainActor
final class SentinelAppDelegate: NSObject, NSApplicationDelegate, NSPopoverDelegate, UNUserNotificationCenterDelegate {
    private let vm = SentinelViewModel()
    private var statusItem: NSStatusItem?
    private let popover = NSPopover()

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(vm.showInDock ? .regular : .accessory)
        setupMainMenu()

        if Bundle.main.bundleIdentifier != nil {
            UNUserNotificationCenter.current().delegate = self
        }

        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        item.isVisible = true
        if let button = item.button {
            button.image = Self.menuBarImage(hasAlert: false, isSnoozed: false)
            button.toolTip = "AgentSCM"
            button.target = self
            button.action = #selector(handleStatusBarClick(_:))
            button.sendAction(on: [.leftMouseUp, .rightMouseUp])
        }
        statusItem = item

        vm.onBadgeStateChanged = { [weak self] alertCount, isSnoozed in
            guard let self, let button = self.statusItem?.button else { return }
            let hasAlert = alertCount > 0
            button.image = Self.menuBarImage(hasAlert: hasAlert, isSnoozed: isSnoozed)
            button.alphaValue = isSnoozed ? 0.55 : 1.0
            button.setAccessibilityValue(hasAlert ? "\(alertCount) alerts" : "Protected")
            button.toolTip = hasAlert ? "AgentSCM — \(alertCount) needing attention" : "AgentSCM"
            self.updateDockBadge(alertCount: alertCount, isSnoozed: isSnoozed)
        }

        vm.onDockVisibilityChanged = { [weak self] show in
            guard let self else { return }
            NSApp.setActivationPolicy(show ? .regular : .accessory)
            self.updateDockBadge(alertCount: self.vm.alerts.count, isSnoozed: self.vm.isSnoozed)
        }

        let hosting = NSHostingController(rootView: TwilightSentinelPopover(vm: vm))
        hosting.view.wantsLayer = true
        let targetHeight = min(640, max(520, (NSScreen.main?.visibleFrame.height ?? 800) * 0.78))
        popover.contentViewController = hosting
        popover.contentSize = NSSize(width: 404, height: targetHeight)
        popover.behavior = .transient
        popover.animates = true
        popover.delegate = self

        // Only auto-open when explicitly invoked with --reopen (never on silent login startup).
        if CommandLine.arguments.contains("--reopen") {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in
                self?.showPopover()
            }
        }
    }

    private func updateDockBadge(alertCount: Int, isSnoozed: Bool) {
        guard vm.showInDock else {
            NSApp.dockTile.badgeLabel = nil
            return
        }
        NSApp.dockTile.badgeLabel = (alertCount > 0 && !isSnoozed) ? "\(alertCount)" : nil
        NSApp.dockTile.display()
    }

    private func setupMainMenu() {
        let mainMenu = NSMenu()
        let appItem = NSMenuItem()
        let appMenu = NSMenu(title: "AgentSCM")
        let refreshItem = NSMenuItem(title: "Refresh Health", action: #selector(refreshFromMenu), keyEquivalent: "r")
        refreshItem.target = self
        appMenu.addItem(refreshItem)
        appMenu.addItem(.separator())
        let quitItem = NSMenuItem(title: "Quit AgentSCM", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appMenu.addItem(quitItem)
        appItem.submenu = appMenu
        mainMenu.addItem(appItem)
        NSApp.mainMenu = mainMenu
    }

    @objc private func refreshFromMenu() {
        vm.refresh(checkHub: true)
    }

    @objc private func snoozeFromMenu() {
        vm.toggleSnooze()
    }

    func popoverDidClose(_ notification: Notification) {
        statusItem?.button?.highlight(false)
        vm.clearEphemeralSecrets()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        showPopover()
        return false
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        [.banner, .sound, .badge]
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        await MainActor.run {
            self.showPopover()
        }
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            guard url.scheme?.lowercased() == "agentscm",
                  url.absoluteString.count <= 4096,
                  let host = url.host?.lowercased()
            else {
                continue
            }
            if host == "reopen" || host == "popup" || host == "menu" {
                showPopover()
            } else if host == "connect" {
                if let comps = URLComponents(url: url, resolvingAgainstBaseURL: false),
                   let hub = comps.queryItems?.first(where: { $0.name == "hub" })?.value,
                   vm.isSafeHubURL(hub) {
                    vm.connectMode = .selfHosted
                    vm.customHubURL = hub
                    vm.connectHubExpanded = true
                }
                showPopover()
            }
        }
    }

    @objc private func handleStatusBarClick(_ sender: Any?) {
        if NSApp.currentEvent?.type == .rightMouseUp {
            showContextMenu()
            return
        }
        if popover.isShown {
            popover.performClose(sender)
        } else {
            showPopover()
        }
    }

    private func showContextMenu() {
        guard let item = statusItem, let button = item.button else { return }
        let menu = NSMenu()
        let refresh = NSMenuItem(title: "Refresh Health", action: #selector(refreshFromMenu), keyEquivalent: "")
        refresh.target = self
        menu.addItem(refresh)

        let snooze = NSMenuItem(
            title: vm.isSnoozed ? "Unsnooze Alerts" : "Snooze Alerts (30m)",
            action: #selector(snoozeFromMenu),
            keyEquivalent: ""
        )
        snooze.target = self
        menu.addItem(snooze)

        menu.addItem(.separator())
        menu.addItem(NSMenuItem(title: "Quit AgentSCM", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"))

        item.menu = menu
        button.performClick(nil)
        item.menu = nil
    }

    private func showPopover() {
        vm.refresh(checkHub: false)
        guard let button = statusItem?.button,
              let win = button.window,
              win.screen != nil,
              win.frame.origin != .zero,
              win.frame.size.width > 0.0
        else {
            return
        }
        if !popover.isShown {
            if #available(macOS 14.0, *) {
                NSApp.activate()
            } else {
                NSApp.activate(ignoringOtherApps: true)
            }
            button.highlight(true)
            popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
            popover.contentViewController?.view.window?.makeKey()
        }
    }

    private static func menuBarImage(hasAlert: Bool, isSnoozed: Bool) -> NSImage? {
        guard let url = Bundle.main.url(forResource: "MenuBarIcon@2x", withExtension: "png")
            ?? Bundle.main.url(forResource: "MenuBarIcon", withExtension: "png"),
            let base = NSImage(contentsOf: url)
        else {
            let sym = NSImage(systemSymbolName: "checkmark.shield.fill", accessibilityDescription: "AgentSCM")
            sym?.isTemplate = true
            return sym
        }
        if !hasAlert || isSnoozed {
            base.size = NSSize(width: 18, height: 18)
            base.isTemplate = true
            return base
        }

        let canvas = NSSize(width: 22, height: 18)
        let composed = NSImage(size: canvas, flipped: false) { _ in
            base.draw(
                in: NSRect(x: 0, y: 0.5, width: 17, height: 17),
                from: .zero,
                operation: .sourceOver,
                fraction: 1.0
            )
            let cutoutRect = NSRect(x: 10.5, y: 0.0, width: 11.0, height: 11.0)
            NSGraphicsContext.current?.cgContext.setBlendMode(.clear)
            NSBezierPath(ovalIn: cutoutRect).fill()
            NSGraphicsContext.current?.cgContext.setBlendMode(.normal)

            let badgeRect = NSRect(x: 11.5, y: 1.0, width: 9.0, height: 9.0)
            NSColor.black.setStroke()
            let ring = NSBezierPath(ovalIn: badgeRect)
            ring.lineWidth = 1.4
            ring.stroke()

            let dotRect = NSRect(x: badgeRect.midX - 0.85, y: badgeRect.minY + 1.6, width: 1.7, height: 1.7)
            NSColor.black.setFill()
            NSBezierPath(ovalIn: dotRect).fill()

            let stemRect = NSRect(x: badgeRect.midX - 0.8, y: badgeRect.minY + 4.1, width: 1.6, height: 3.3)
            NSBezierPath(roundedRect: stemRect, xRadius: 0.6, yRadius: 0.6).fill()
            return true
        }
        composed.isTemplate = true
        return composed
    }
}

@main
struct AgentSCMSentinelMain {
    static func main() {
        let app = NSApplication.shared
        let delegate = SentinelAppDelegate()
        app.delegate = delegate
        withExtendedLifetime(delegate) {
            app.run()
        }
    }
}
