import Foundation
import Observation
import SwiftUI

extension Notification.Name {
    /// Focus the reply/chat composer for a docket (`object`: docket id `String`, or `nil` for active).
    static let focusReplyComposer = Notification.Name("WheelhouseFocusReplyComposer")
    /// Focus the reply box on a specific `MessageCard` (`object`: message id `Int`).
    static let focusMessageReply = Notification.Name("WheelhouseFocusMessageReply")
}

// ---- Phase 4: 5-second delayed undo & Inbox helpers ----

/// Schedules high-consequence actions (Post review, Discard, Deny prompt) with
/// a 5-second undo window. Nothing is sent until the timer expires; tapping Undo
/// (or clicking the pending button again) cancels cleanly with zero side effects.
@Observable @MainActor
final class DelayedUndo {
    static let shared = DelayedUndo()
    nonisolated static let defaultDelay: Duration = .seconds(5)

    let defaultDelay: Duration
    private(set) var pending: Set<String> = []
    @ObservationIgnored private var tasks: [String: Task<Void, Never>] = [:]

    init(delay: Duration = DelayedUndo.defaultDelay) {
        self.defaultDelay = delay
    }

    func isPending(_ key: String) -> Bool {
        pending.contains(key)
    }

    func schedule(
        key: String,
        toastMessage: String? = nil,
        store: Store? = nil,
        delay: Duration? = nil,
        action: @escaping @MainActor () async -> Void
    ) {
        tasks[key]?.cancel()
        pending.insert(key)
        let wait = delay ?? defaultDelay
        tasks[key] = Task { @MainActor [weak self] in
            try? await Task.sleep(for: wait)
            guard !Task.isCancelled, let self, self.pending.contains(key) else { return }
            self.pending.remove(key)
            self.tasks.removeValue(forKey: key)
            await action()
        }
        if let store, let toastMessage {
            store.toast(toastMessage, action: ("Undo", { [weak self] in
                self?.cancel(key, store: store)
            }))
        }
    }

    @discardableResult
    func cancel(_ key: String, store: Store? = nil) -> Bool {
        tasks.removeValue(forKey: key)?.cancel()
        let existed = pending.remove(key) != nil
        if existed, let store {
            store.toast("Cancelled")
        }
        return existed
    }

    func cancelAll() {
        for task in tasks.values { task.cancel() }
        tasks.removeAll()
        pending.removeAll()
    }
}

/// Strips Markdown syntax (headings, bullets, checklists, blockquotes, links,
/// emphasis, inline code, fenced delimiters) and returns at most `maxLines`
/// non-empty lines for compact Inbox/card previews.
func inboxBodyPreview(_ text: String, maxLines: Int = 3) -> String {
    guard maxLines > 0 else { return "" }
    var out: [String] = []
    let rawLines = text.replacingOccurrences(of: "\r\n", with: "\n").components(separatedBy: "\n")
    for raw in rawLines {
        var line = raw.trimmingCharacters(in: .whitespaces)
        if line.isEmpty { continue }
        // Skip code fence delimiters and horizontal rules.
        if line.hasPrefix("```") || line.hasPrefix("~~~") { continue }
        if line.range(of: #"^([-*_])(\s*\1){2,}$"#, options: .regularExpression) != nil { continue }
        // Strip leading blockquote markers.
        while line.hasPrefix(">") {
            line = String(line.dropFirst()).trimmingCharacters(in: .whitespaces)
        }
        // Strip leading Markdown heading hashes.
        line = line.replacingOccurrences(of: #"^#{1,6}\s+"#, with: "", options: .regularExpression)
        // Strip leading checklist / bullet / ordered list markers.
        line = line.replacingOccurrences(of: #"^(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s+)?"#, with: "", options: .regularExpression)
        // Strip Markdown images ![alt](url) -> alt and links [label](url) -> label.
        line = line.replacingOccurrences(of: #"!\[([^\]]*)\]\([^)]+\)"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"\[([^\]]+)\]\([^)]+\)"#, with: "$1", options: .regularExpression)
        // Strip inline emphasis, strikethrough, and code backticks.
        line = line.replacingOccurrences(of: #"`([^`]+)`"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"\*\*([^*]+)\*\*"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"__([^_]+)__"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"~~([^~]+)~~"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"(?<!\w)\*([^*]+)\*(?!\w)"#, with: "$1", options: .regularExpression)
        line = line.replacingOccurrences(of: #"(?<!\w)_([^_]+)_(?!\w)"#, with: "$1", options: .regularExpression)
        line = line.trimmingCharacters(in: .whitespaces)
        if !line.isEmpty {
            out.append(line)
            if out.count >= maxLines { break }
        }
    }
    return out.joined(separator: "\n")
}

/// True for message options that ask for a revision (matching `/^revise\b/i`)
/// so the UI asks for words instead of blindly sending an empty string.
func isReviseOption(_ label: String) -> Bool {
    let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.range(of: #"^revise\b"#, options: [.regularExpression, .caseInsensitive]) != nil
}

/// True for destructive message options matching `/^discard$/i` that require
/// the 5-second delayed undo window.
func isDiscardOption(_ label: String) -> Bool {
    label.trimmingCharacters(in: .whitespacesAndNewlines).caseInsensitiveCompare("discard") == .orderedSame
}

/// Persists snoozed Inbox item IDs and expiry timestamps (epoch seconds) in
/// `UserDefaults` under `"wh.snooze"`.
@Observable @MainActor
final class InboxSnoozeStore {
    static let shared = InboxSnoozeStore()
    nonisolated static let defaultKey = "wh.snooze"

    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let key: String
    private(set) var entries: [String: Double]

    init(defaults: UserDefaults = .standard, key: String = InboxSnoozeStore.defaultKey) {
        self.defaults = defaults
        self.key = key
        self.entries = Self.load(defaults: defaults, key: key)
    }

    private static func load(defaults: UserDefaults, key: String) -> [String: Double] {
        guard let raw = defaults.dictionary(forKey: key) else { return [:] }
        var out: [String: Double] = [:]
        for (k, v) in raw {
            if let d = v as? Double { out[k] = d }
            else if let n = v as? NSNumber { out[k] = n.doubleValue }
        }
        return out
    }

    private func save() {
        defaults.set(entries, forKey: key)
    }

    func isSnoozed(_ id: String, now: Date = .now) -> Bool {
        guard let exp = entries[id] else { return false }
        return exp > now.timeIntervalSince1970
    }

    func until(_ id: String, now: Date = .now) -> Date? {
        guard let exp = entries[id], exp > now.timeIntervalSince1970 else { return nil }
        return Date(timeIntervalSince1970: exp)
    }

    func snooze(_ id: String, for duration: TimeInterval = 30 * 60, now: Date = .now) {
        snoozeUntil(id, until: now.addingTimeInterval(duration))
    }

    func snoozeUntil(_ id: String, until: Date) {
        entries[id] = until.timeIntervalSince1970
        save()
    }

    func unsnooze(_ id: String) {
        guard entries.removeValue(forKey: id) != nil else { return }
        save()
    }

    func unsnoozeAll() {
        guard !entries.isEmpty else { return }
        entries.removeAll()
        save()
    }

    func prune(now: Date = .now) {
        let cutoff = now.timeIntervalSince1970
        let next = entries.filter { $0.value > cutoff }
        if next.count != entries.count {
            entries = next
            save()
        }
    }

    static func tomorrowMorning(from now: Date = .now, calendar: Calendar = .current) -> Date {
        let start = calendar.startOfDay(for: now)
        let tomorrow = calendar.date(byAdding: .day, value: 1, to: start) ?? now.addingTimeInterval(24 * 3600)
        return calendar.date(bySettingHour: 9, minute: 0, second: 0, of: tomorrow) ?? tomorrow.addingTimeInterval(9 * 3600)
    }
}

/// How the Inbox arranges visible items.
enum InboxGrouping: String, CaseIterable, Identifiable {
    case priority, docket
    var id: String { rawValue }
    var label: String {
        switch self {
        case .priority: "Priority"
        case .docket: "Docket"
        }
    }
}

struct InboxGroup: Identifiable, Equatable {
    let id: String
    let label: String
    let docketId: String?
    let items: [InboxItem]
}

/// Group Inbox items by priority (flat order) or by docket (preserving the
/// priority order of each docket's highest-priority item).
func groupInboxItems(_ items: [InboxItem], by grouping: InboxGrouping) -> [InboxGroup] {
    guard !items.isEmpty else { return [] }
    switch grouping {
    case .priority:
        return [InboxGroup(id: "priority", label: "Needs you", docketId: nil, items: items)]
    case .docket:
        var order: [String] = []
        var buckets: [String: [InboxItem]] = [:]
        for item in items {
            let key = item.docketId
            if buckets[key] == nil { order.append(key) }
            buckets[key, default: []].append(item)
        }
        return order.compactMap { key in
            guard let list = buckets[key], let first = list.first else { return nil }
            return InboxGroup(
                id: "docket:\(key)",
                label: first.docket?.title ?? first.title,
                docketId: key,
                items: list
            )
        }
    }
}

/// Filters Inbox items by repository, session, and/or runtime.
struct InboxFilter: Equatable {
    var repo: String? = nil
    var session: String? = nil
    var runtime: String? = nil

    var isActive: Bool { repo != nil || session != nil || runtime != nil }

    mutating func clear() {
        repo = nil
        session = nil
        runtime = nil
    }

    static func repo(of item: InboxItem, tasks: [BuildTask] = []) -> String? {
        if let r = item.pr?.repo, !r.isEmpty { return r }
        if let key = item.docket?.review?.key, let hash = key.firstIndex(of: "#") {
            let r = String(key[..<hash])
            if !r.isEmpty { return r }
        }
        if let dId = item.docket?.id, let t = tasks.first(where: { $0.docket == dId }), !t.repo.isEmpty {
            return t.repo
        }
        if let cwd = item.agent?.cwd ?? item.live?.cwd ?? item.docket?.agent?.cwd, !cwd.isEmpty {
            let name = (cwd as NSString).lastPathComponent
            if !name.isEmpty { return name }
        }
        return nil
    }

    static func session(of item: InboxItem) -> String? {
        let s = item.agent?.rexSession ?? item.live?.rexSession ?? item.docket?.agent?.rexSession ?? ""
        return s.isEmpty ? nil : s
    }

    static func runtime(of item: InboxItem) -> String? {
        if let a = item.agent { return a.runtime }
        if let l = item.live { return l.runtime }
        if let d = item.docket, d.live != nil || d.agent != nil { return d.runtime }
        return nil
    }

    func matches(_ item: InboxItem, tasks: [BuildTask] = []) -> Bool {
        if let repo, Self.repo(of: item, tasks: tasks) != repo { return false }
        if let session, Self.session(of: item) != session { return false }
        if let runtime, Self.runtime(of: item) != runtime { return false }
        return true
    }

    func apply(_ items: [InboxItem], tasks: [BuildTask] = []) -> [InboxItem] {
        guard isActive else { return items }
        return items.filter { matches($0, tasks: tasks) }
    }

    static func facets(from items: [InboxItem], tasks: [BuildTask] = []) -> (repos: [String], sessions: [String], runtimes: [String]) {
        let repos = Array(Set(items.compactMap { repo(of: $0, tasks: tasks) })).sorted()
        let sessions = Array(Set(items.compactMap { session(of: $0) })).sorted()
        let runtimes = Array(Set(items.compactMap { runtime(of: $0) })).sorted { ($0 == "Rex" ? 0 : 1, $0) < ($1 == "Rex" ? 0 : 1, $1) }
        return (repos, sessions, runtimes)
    }
}

func verdictWord(_ v: String?) -> String {
    switch v {
    case "APPROVED": "Approved"
    case "CHANGES_REQUESTED": "Changes requested"
    case "DISMISSED": "Dismissed"
    case "COMMENTED": "Commented"
    case let v?: v.replacingOccurrences(of: "_", with: " ").lowercased()
    default: ""
    }
}

struct VerdictChip: View {
    let v: String?
    var body: some View {
        if let v {
            Chip(text: verdictWord(v), color: v == "APPROVED" ? K.working : v == "CHANGES_REQUESTED" ? K.error : K.muted)
        }
    }
}

struct RiskChip: View {
    let level: String?
    var body: some View {
        if let level { Chip(text: "Risk \(level)", color: K.risk(level)) }
    }
}

/// A protocol's steps, with where it is now.
struct Steps: View {
    let steps: [String]
    let at: Int
    var body: some View {
        HStack(spacing: 0) {
            ForEach(Array(steps.enumerated()), id: \.offset) { i, s in
                HStack(spacing: 6) {
                    Circle()
                        .fill(i < at ? K.accent : i == at ? K.blocked : K.line2)
                        .frame(width: 7, height: 7)
                        .overlay { if i == at { Circle().stroke(K.blocked.opacity(0.35), lineWidth: 4) } }
                    Text(s).font(.system(size: 12, weight: i == at ? .semibold : .regular)).foregroundStyle(i <= at ? K.text : K.muted)
                }
                if i < steps.count - 1 {
                    Rectangle().fill(i < at ? K.accent.opacity(0.5) : K.line).frame(height: 1).frame(minWidth: 12, maxWidth: 40).padding(.horizontal, 8)
                }
            }
        }
    }
}

// ---- reviews ----

/// What a PR's review is doing, in a couple of words.
func phaseText(_ p: ReviewPr, paused: Bool = false) -> String {
    if p.attention?.kind == "ready" { return "Ready to post" }
    switch p.state {
    case "queued": return p.startError != nil ? "Didn't start" : paused ? "Queued · paused" : "Queued"
    case "reviewing":
        if p.phase == "checking" { return "Checking" }
        if p.phase == "awaiting" { return "Ready to post" }
        return "Reviewing \(p.reviewersDone)/\(p.reviewersTotal)"
    case "posted": return "Waiting on the author"
    case "unrequested": return "No longer asked"
    case "merged": return "Merged"
    case "closed": return "Closed"
    case "cleaned": return "Done"
    default: return p.state
    }
}

func reviewLive(_ p: ReviewPr) -> LiveState {
    if let k = p.attention?.kind { return k == "ready" || k == "blocked" ? .blocked : .error }
    if p.state == "reviewing" { return .working }
    if ["posted", "cleaned", "merged"].contains(p.state) { return .done }
    return .idle
}

/// Post, Preview and Dismiss for a round. Post only when it waits for you:
/// the hub posts the draft you saw (its digest), or refuses.
struct ReviewActions: View {
    let p: ReviewPr
    var small = false
    @Environment(Store.self) private var store
    @State private var busy: String?
    @State private var preview: (text: String, digest: String?)?
    @State private var showing = false

    private var postUndoKey: String { "post-review-\(p.fullKey)" }

    var body: some View {
        let undo = DelayedUndo.shared
        let postPending = undo.isPending(postUndoKey)
        if p.state == "reviewing" {
            HStack(spacing: 6) {
                if p.ready {
                    if postPending {
                        Button("Posting… Undo") { undo.cancel(postUndoKey, store: store) }
                            .buttonStyle(.borderedProminent).tint(K.blocked)
                            .help("Cancel posting the review of \(p.key)")
                    } else {
                        Button(busy == "post" ? "Posting…" : "Post") { schedulePost(digest: preview?.digest) }
                            .buttonStyle(.borderedProminent).tint(K.accent)
                            .help("Post the checked review to GitHub as you (5s undo)")
                    }
                }
                if p.phase == "awaiting" || p.phase == "checking" {
                    Button(busy == "preview" ? "Loading…" : "Preview") { show() }
                }
                Button(busy == "dismiss" ? "Dismissing…" : "Dismiss") { dismissNow() }
                    .help("End this round without posting anything")
            }
            .controlSize(small ? .small : .regular)
            .disabled(busy != nil)
            .sheet(isPresented: $showing) {
                ReviewPreview(p: p, text: preview?.text ?? "", ready: p.ready, post: { schedulePost(digest: preview?.digest) }, dismiss: { dismissNow() })
            }
        }
    }

    private func schedulePost(digest: String?) {
        showing = false
        let pr = p
        let undoKey = postUndoKey
        DelayedUndo.shared.schedule(
            key: undoKey,
            toastMessage: "Posting review of \(pr.key) in 5s…",
            store: store
        ) {
            busy = "post"
            _ = await store.post(pr, digest: digest)
            busy = nil
        }
    }

    private func dismissNow() {
        DelayedUndo.shared.cancel(postUndoKey)
        busy = "dismiss"
        showing = false
        Task {
            _ = await store.dismissReview(p)
            busy = nil
        }
    }

    private func show() {
        busy = "preview"
        Task {
            preview = await store.preview(p)
            busy = nil
            showing = preview != nil
        }
    }
}

struct ReviewPreview: View {
    let p: ReviewPr
    let text: String
    let ready: Bool
    let post: () -> Void
    let dismiss: () -> Void
    @Environment(\.dismiss) private var close

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("Review of \(p.key) · round \(p.round), as it would post").font(.headline)
                Spacer()
                if let u = p.url { Link("Open the PR", destination: u) }
            }
            .padding(16)
            Divider()
            ScrollView { MarkdownView(text: text).padding(20) }
            Divider()
            HStack {
                Text(ready ? "Posts from your GitHub account, with the footer above." : "The checker hasn't finished; this is its draft so far.")
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                Spacer()
                Button("Close") { close() }.keyboardShortcut(.cancelAction)
                Button("Dismiss") { dismiss() }
                if ready { Button("Post Review") { post() }.buttonStyle(.borderedProminent).tint(K.accent).keyboardShortcut(.defaultAction) }
            }
            .padding(16)
        }
        .frame(minWidth: 680, idealWidth: 760, minHeight: 520, idealHeight: 680)
    }
}

/// A Review docket's PR: where its round is, who reviews it, what needs you,
/// and how earlier rounds went.
struct ReviewPanel: View {
    let d: Docket
    @Environment(Store.self) private var store
    @State private var allRounds = false

    var body: some View {
        if store.reviewOn, let p = store.pr(for: d.id) {
            let a = p.attention
            Panel(alert: a != nil) {
                HStack(spacing: 7) {
                    Image(systemName: "arrow.triangle.pull").foregroundStyle(K.muted)
                    Group {
                        if let u = p.url { Link("\(p.repo)#\(p.pr)", destination: u) } else { Text("\(p.repo)#\(p.pr)") }
                    }
                    .font(.system(size: 13, weight: .semibold)).lineLimit(1).truncationMode(.middle)
                    Text("\(p.author.map { "by \($0) · " } ?? "")round \(max(p.round, 1))").foregroundStyle(K.muted).lineLimit(1).fixedSize()
                    Spacer()
                    VerdictChip(v: p.state == "reviewing" ? nil : p.verdict)
                    RiskChip(level: p.mergeRisk)
                }
                .font(.system(size: 12.5))
                if p.state == "reviewing" || p.state == "queued" {
                    let at = p.state != "reviewing" ? -1 : p.phase == "checking" ? 1 : p.phase == "awaiting" ? 2 : 0
                    let auto = (p.post ?? store.reviewPost) == "auto"
                    Steps(steps: auto ? ["Reviewers \(p.reviewersDone)/\(p.reviewersTotal)", "Checker", "Posted"] : ["Reviewers \(p.reviewersDone)/\(p.reviewersTotal)", "Checker", "Your call", "Posted"], at: auto && at >= 2 ? at - 1 : at)
                } else {
                    Text("\(phaseText(p, paused: store.reviewPaused))\(p.postedAt.map { " · last posted \(agoLong($0))" } ?? "")").font(.system(size: 12)).foregroundStyle(K.muted)
                }
                if p.state == "reviewing", !p.reviewers.isEmpty {
                    HStack(spacing: 6) {
                        ForEach(p.reviewers, id: \.name) { r in Chip(text: "\(r.name)\(r.effort.map { " · \($0)" } ?? "")", color: K.text2) }
                        if let e = p.checkerEffort { Chip(text: "checker · \(e)", color: K.text2) }
                    }
                }
                if let a {
                    Callout(tone: a.kind == "ready" || a.kind == "blocked" ? .blocked : .error) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(attentionTitle(a)).font(.system(size: 13, weight: .semibold))
                            if a.kind == "ready", p.draft != nil {
                                Text(draftLine(p) ?? "").font(.system(size: 12.5)).foregroundStyle(K.text2)
                                if let v = p.draft?.verdict { Text(v).font(.system(size: 12.5)).foregroundStyle(K.text2).lineLimit(3) }
                                if let w = p.waitsWhy { Text("Waits for you: \(w)").font(.system(size: 12.5)).foregroundStyle(K.muted).fixedSize(horizontal: false, vertical: true) }
                            } else {
                                Text(a.text).font(.system(size: 12.5)).foregroundStyle(K.text2).textSelection(.enabled)
                            }
                        }
                        Spacer(minLength: 8)
                        ReviewActions(p: p, small: true)
                    }
                } else if p.state == "reviewing" {
                    ReviewActions(p: p, small: true)
                }
                if let i = p.implementation { MarkdownView(text: i, size: 12.5) }
                if !p.history.isEmpty {
                    VStack(spacing: 0) {
                        ForEach(allRounds ? p.history : Array(p.history.prefix(2))) { h in
                            VStack(alignment: .leading, spacing: 3) {
                                HStack(spacing: 8) {
                                    Text("R\(h.round)").font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.muted)
                                    VerdictChip(v: h.verdict)
                                    RiskChip(level: h.mergeRisk)
                                    Spacer()
                                    if let t = h.tokens { Text("\(tokens(t)) tok").foregroundStyle(K.faint).fixedSize() }
                                    Text(ago(h.at)).foregroundStyle(K.faint).help(stamp(h.at)).fixedSize()
                                    if let u = h.url { Link(destination: u) { Image(systemName: "arrow.up.right.square") }.help("The review on GitHub") }
                                }
                                Text([h.blocking.map { "\($0) blocking · \(h.nonBlocking ?? 0) non-blocking" } ?? (h.by == "you" ? "by you" : nil), h.found.isEmpty ? nil : h.found].compactMap { $0 }.joined(separator: "  ·  "))
                                    .foregroundStyle(K.muted).lineLimit(1).truncationMode(.tail)
                                    .help("Findings kept from each reviewer")
                                    .padding(.leading, 28)
                            }
                            .font(.system(size: 12))
                            .padding(.vertical, 6)
                            Divider().opacity(0.5)
                        }
                        if p.history.count > 2 {
                            Button(allRounds ? "Fewer rounds" : "All \(p.history.count) rounds") { allRounds.toggle() }.buttonStyle(.link).font(.system(size: 12)).padding(.top, 4)
                        }
                    }
                }
            }
        }
    }

    private func attentionTitle(_ a: Attention) -> String {
        switch a.kind {
        case "ready": "Round \(a.round) is ready to post"
        case "start-failed": "Round \(a.round) didn't start"
        case "stalled": "The round stalled"
        case "pane-closed": "A pane closed mid-round"
        case "blocked": "An agent is blocked"
        default: "Something went wrong"
        }
    }
}

func tokens(_ n: Int) -> String {
    n >= 1_000_000 ? String(format: "%.1fM", Double(n) / 1e6) : n >= 1000 ? "\(n / 1000)k" : "\(n)"
}

// ---- builds ----

func buildPhase(_ t: BuildTask) -> String {
    switch t.state {
    case "queued": return t.startError != nil ? "Didn't start" : "Queued"
    case "open": return t.asks.contains("address") ? "Feedback: your call" : t.rounds > 0 ? "PR open · \(plural(t.rounds, "round"))" : "PR open"
    case "merged": return "Merged"
    case "closed": return "Closed"
    case "discarded": return "Discarded"
    default: break
    }
    return [
        "planning": "Planning", "not_ready": "Not ready: your call", "plan_gate": "Plan: your call", "building": "Building",
        "checking": "Checking (check \(t.checkN))", "prereview": "Pre-review \(t.j["prereview"]["n"].int ?? 1)", "preview_gate": "Preview: your call", "open_gate": "Ready to open", "opening": "Opening",
        "addressing": "Round \(t.round["n"].int ?? t.rounds): addressing", "push_gate": "Round \(t.round["n"].int ?? t.rounds): your call", "pushing": "Pushing",
    ][t.phase ?? ""] ?? "Working"
}

func buildLive(_ t: BuildTask) -> LiveState {
    if let a = t.attention { return a.kind == "blocked" ? .blocked : .error }
    if t.needsYou { return .blocked }
    if t.state == "active" { return .working }
    if t.state == "open" || t.state == "merged" { return .done }
    return .idle
}

struct BuildPanel: View {
    let d: Docket
    @Environment(Store.self) private var store

    var body: some View {
        if let t = store.task(for: d.id) {
            Panel(alert: t.attention != nil) {
                HStack(spacing: 7) {
                    Image(systemName: "hammer").foregroundStyle(K.muted)
                    Text("Build").font(.system(size: 13, weight: .semibold))
                    Text("into \(t.repo)").foregroundStyle(K.muted)
                    if let b = t.branch { Text("· \(b)").font(.system(size: 12, design: .monospaced)).foregroundStyle(K.muted).help("from \(t.base ?? "main")") }
                    Spacer()
                    if let u = t.prURL { Link("PR #\(t.prNumber ?? 0)", destination: u) }
                    if t.state == "active" || t.state == "queued" {
                        let undoKey = "discard-build-\(d.id)"
                        let pending = DelayedUndo.shared.isPending(undoKey)
                        Button(pending ? "Discarding… Undo" : "Discard") {
                            if pending {
                                DelayedUndo.shared.cancel(undoKey, store: store)
                            } else {
                                DelayedUndo.shared.schedule(key: undoKey, toastMessage: "Discarding \(d.id)'s Build in 5s…", store: store) {
                                    store.discardBuild(d.id)
                                }
                            }
                        }
                        .controlSize(.small)
                        .help(pending ? "Cancel discarding this Build" : "Stop the Build: its panes close and its worktree goes; the branch stays (5s undo)")
                    }
                }
                .font(.system(size: 12.5))
                if let n = t.round["n"].int {
                    let round: [(String, [String])] = [("Feedback", []), ("Round \(n)", ["addressing"]), ("Check", ["checking"]), ("Your call", ["push_gate"]), ("Pushed", ["pushing"])]
                    Steps(steps: round.map(\.0), at: round.firstIndex { $0.1.contains(t.phase ?? "") } ?? 1)
                    if let sum = t.round["summary"].text {
                        Text("Round \(n): \(sum)\(t.round["update"].str.map { $0 == "rebase" ? " · rebasing onto \(t.base ?? "the base")" : " · merging \(t.base ?? "the base")" } ?? "")")
                            .font(.system(size: 12)).foregroundStyle(K.muted)
                    }
                } else if ["active", "queued", "open"].contains(t.state) {
                    let steps: [(String, [String])] = [("Plan", ["planning", "not_ready"]), ("Your call", ["plan_gate"]), ("Build", ["building"]), ("Check", ["checking", "prereview", "preview_gate"]), ("Open", ["open_gate", "opening"])]
                    let at = t.state == "open" || t.state == "merged" ? steps.count : t.state == "queued" ? -1 : steps.firstIndex { $0.1.contains(t.phase ?? "") } ?? 0
                    Steps(steps: steps.enumerated().map { i, s in s.0 == "Check" && i == at && t.checkN > 0 ? "Check \(t.checkN)" : s.0 == "Your call" && i == at ? "Plan: your call" : s.0 }, at: at)
                } else {
                    Text("\(buildPhase(t))\(t.why.map { ": \($0)" } ?? "")").font(.system(size: 12)).foregroundStyle(K.muted)
                }
                if let a = t.attention {
                    Callout(tone: a.kind == "blocked" ? .blocked : .error) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(["stalled": "The Build stalled", "start-failed": "The Build didn't start", "pane-closed": "An agent's pane closed", "blocked": "An agent is blocked"][a.kind] ?? "Something went wrong").font(.system(size: 13, weight: .semibold))
                            Text(a.text).font(.system(size: 12.5)).foregroundStyle(K.text2).textSelection(.enabled)
                        }
                    }
                }
                HStack(spacing: 6) {
                    Chip(text: "builder · \(t.builder["agent"].str ?? "claude")\(t.builder["effort"].str.map { " · \($0)" } ?? "")", color: K.text2)
                    Chip(text: "checker · \(t.checker["agent"].str ?? "claude")\(t.checker["effort"].str.map { " · \($0)" } ?? "")", color: K.text2)
                    if t.planVersion > 0 { Chip(text: "plan v\(t.planVersion)", color: K.text2) }
                    if t.fixUsed > 0 { Chip(text: plural(t.fixUsed, "fix round"), color: K.text2) }
                }
                let c = t.lastCheck
                if c.exists {
                    let n = c["findings"].array.count
                    (Text("Check \(c["n"].int ?? 0): ").bold() + Text(c["verdict"].str == "pass" ? "passed. " : "found problems. ") + Text(c["summary"].str ?? "") + Text(n > 0 ? " (\(plural(n, "finding")))" : "").foregroundColor(K.muted))
                        .font(.system(size: 12.5))
                }
                if !t.decisions.isEmpty {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(t.decisions, id: \.self) { x in
                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                Text(x["id"].str ?? "").font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.muted)
                                Text(x["question"].str ?? "").foregroundStyle(K.text)
                                Spacer()
                                Text(x["answered"].bool ? x["label"].str ?? "answered" : "open").foregroundStyle(x["answered"].bool ? K.working : K.blocked)
                            }
                            .font(.system(size: 12.5))
                        }
                    }
                }
            }
        }
    }
}

// ---- messages ----

/// A message waiting for you: its words, its options as buttons, and a reply.
struct MessageCard: View {
    let m: Msg
    var compact = false
    @Environment(Store.self) private var store
    @State private var text = ""
    @State private var busy: String?
    @State private var revisingChoice: String?
    @State private var focusSeq = 0

    private func discardKey(_ option: String) -> String { "msg-discard-\(m.id)-\(option)" }

    var body: some View {
        let undo = DelayedUndo.shared
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 7) {
                if m.from == "wheelhouse" { HubAvatar(size: 18) } else { AppAvatar(app: appOfName(m.fromApp), size: 18) }
                Text(m.who).font(.system(size: 12.5, weight: .semibold))
                Text(m.options.isEmpty ? "wrote to you" : "asks you").foregroundStyle(K.muted)
                if let s = m.subject { Text("· \(s)").foregroundStyle(K.text2).lineLimit(1) }
                Spacer()
                Text(agoLong(m.createdAt)).foregroundStyle(K.faint)
                Text("#\(m.id)").font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.faint)
            }
            .font(.system(size: 12.5))
            if compact {
                let preview = inboxBodyPreview(m.body, maxLines: 3)
                if !preview.isEmpty {
                    Text(preview)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text2)
                        .lineLimit(3)
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else {
                MarkdownView(text: m.body)
            }
            if m.preview.exists {
                HStack(spacing: 8) {
                    if let down = m.preview["down"].text {
                        Text("The preview is down: \(down).").foregroundStyle(K.muted)
                    } else if let u = (m.preview["local"].str ?? m.preview["url"].str).flatMap(URL.init(string:)) {
                        Link(destination: u) { Label("Open preview", systemImage: "arrow.up.right.square") }.buttonStyle(.borderedProminent).tint(K.accent).controlSize(.small)
                    }
                    Text(":\(m.preview["app_port"].int ?? 0)").font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.faint)
                }
            }
            if !m.options.isEmpty {
                HStack(spacing: 6) {
                    ForEach(Array(m.options.enumerated()), id: \.offset) { i, o in
                        let pendingDiscard = isDiscardOption(o) && undo.isPending(discardKey(o))
                        if pendingDiscard {
                            Button("Discarding… Undo") { undo.cancel(discardKey(o), store: store) }
                                .buttonStyle(.borderedProminent).tint(K.blocked)
                        } else if i == 0 {
                            Button(busy == o ? "Sending…" : o) { handleOption(o) }.buttonStyle(.borderedProminent).tint(K.accent)
                        } else {
                            Button(busy == o ? "Sending…" : o) { handleOption(o) }
                        }
                    }
                }
                .controlSize(.small)
                .disabled(busy != nil)
            }
            if let choice = revisingChoice {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Revision for “\(choice)”").font(.system(size: 11.5, weight: .medium)).foregroundStyle(K.text2)
                    HStack(alignment: .bottom, spacing: 8) {
                        Editor(text: $text, placeholder: "What should change?", minHeight: 20, maxHeight: 140, focus: true, onSubmit: { sendRevision(choice) }, onCancel: { revisingChoice = nil })
                            .id("revise-\(m.id)-\(focusSeq)")
                            .padding(7)
                            .background(K.main, in: RoundedRectangle(cornerRadius: 7))
                            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.accent.opacity(0.6)))
                        Button("Send revision") { sendRevision(choice) }
                            .buttonStyle(.borderedProminent).tint(K.accent)
                            .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || busy != nil)
                            .help("Send revision (⌘↩)")
                        Button("Cancel") { revisingChoice = nil }
                    }
                    .controlSize(.small)
                }
            } else if !compact {
                HStack(alignment: .bottom, spacing: 8) {
                    Editor(text: $text, placeholder: m.options.isEmpty ? "Reply to \(m.who)…" : "Add words to your choice, or answer in your own…", minHeight: 20, maxHeight: 140, focus: focusSeq > 0, onSubmit: { answer(nil) })
                        .id("reply-\(m.id)-\(focusSeq)")
                        .padding(7)
                        .background(K.main, in: RoundedRectangle(cornerRadius: 7))
                        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line))
                    Button("Reply") { answer(nil) }.disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || busy != nil).help("Reply (⌘↩)")
                    Button("Done") { store.file(m) }.help("File it without answering")
                }
                .controlSize(.small)
            }
        }
        .padding(14)
        .background(K.warningTint.opacity(0.55), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(K.blocked.opacity(0.3)))
        .onReceive(NotificationCenter.default.publisher(for: .focusMessageReply)) { n in
            if let id = n.object as? Int, id == m.id {
                focusSeq += 1
            }
        }
    }

    private func handleOption(_ choice: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if isReviseOption(choice), trimmed.isEmpty {
            revisingChoice = choice
            focusSeq += 1
            return
        }
        if isDiscardOption(choice) {
            let key = discardKey(choice)
            let msg = m
            let words = text
            DelayedUndo.shared.schedule(key: key, toastMessage: "Discarding in 5s…", store: store) {
                busy = choice
                if await store.reply(msg, words, choice: choice) { text = "" }
                busy = nil
            }
            return
        }
        answer(choice)
    }

    private func sendRevision(_ choice: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, busy == nil else { return }
        busy = choice
        Task {
            if await store.reply(m, trimmed, choice: choice) {
                text = ""
                revisingChoice = nil
            }
            busy = nil
        }
    }

    private func answer(_ choice: String?) {
        guard busy == nil, choice != nil || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        busy = choice ?? "reply"
        Task {
            if await store.reply(m, text, choice: choice) {
                text = ""
                revisingChoice = nil
            }
            busy = nil
        }
    }
}

/// An agent's message to you on another Mac: answered from here through that
/// Mac's hub, at once; while it's asleep, greyed with nothing to press.
struct FleetMessageCard: View {
    let m: FleetMessage
    var compact = false
    @Environment(Store.self) private var store
    @State private var text = ""
    @State private var busy: String?

    var body: some View {
        let off = !m.answerableHere || busy != nil
        VStack(alignment: .leading, spacing: compact ? 6 : 10) {
            // In an Inbox row, the row says who and what: only the words and the buttons.
            if !compact {
                HStack(spacing: 7) {
                    AppAvatar(app: appOfName(m.fromApp), size: 18)
                    Text(m.who).font(.system(size: 12.5, weight: .semibold))
                    Text(m.options.isEmpty ? "wrote to you" : "asks you").foregroundStyle(K.muted)
                    if let s = m.subject { Text("· \(s)").foregroundStyle(K.text2).lineLimit(1) }
                    Spacer()
                    NodeChip(node: m.node)
                    if let at = m.createdAt { Text(agoLong(at)).foregroundStyle(K.faint) }
                }
                .font(.system(size: 12.5))
            }
            if compact {
                let preview = inboxBodyPreview(m.body, maxLines: 3)
                if !preview.isEmpty {
                    Text(preview).font(.system(size: 12)).foregroundStyle(K.text2).lineLimit(3).fixedSize(horizontal: false, vertical: true)
                }
            } else {
                MarkdownView(text: m.body)
            }
            if m.cut { Text("Cut short here: read it whole on \(m.node).").font(.system(size: 11.5)).foregroundStyle(K.muted) }
            if m.away { Text("\(Fleet.waitingOn(m.node)): you can answer once it's back.").font(.system(size: 11.5)).foregroundStyle(K.muted) }
            if !m.away, !m.answers {
                Text("\(macName(m.node)) doesn't take this Mac's answers: answer it on \(macName(m.node)), or add this Mac to fleet.answer in its settings.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if !m.options.isEmpty {
                HStack(spacing: 6) {
                    ForEach(Array(m.options.enumerated()), id: \.offset) { i, o in
                        if i == 0 {
                            Button(busy == o ? "Sending…" : o) { send(o) }.buttonStyle(.borderedProminent).tint(K.accent)
                        } else {
                            Button(busy == o ? "Sending…" : o) { send(o) }
                        }
                    }
                }
                .controlSize(.small)
                .disabled(off)
            }
            if !compact, m.answerableHere {
                HStack(alignment: .bottom, spacing: 8) {
                    Editor(text: $text, placeholder: m.options.isEmpty ? "Reply to \(m.who)…" : "Add words to your choice, or answer in your own…", minHeight: 20, maxHeight: 140, focus: false, onSubmit: { send(nil) })
                        .padding(7)
                        .background(K.main, in: RoundedRectangle(cornerRadius: 7))
                        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line))
                    Button(busy == "reply" ? "Sending…" : "Reply") { send(nil) }
                        .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || off)
                        .help("Reply (⌘↩)")
                }
                .controlSize(.small)
            }
        }
        .opacity(m.away ? 0.6 : 1)
    }

    private func send(_ choice: String?) {
        guard m.answerableHere, busy == nil, choice != nil || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        busy = choice ?? "reply"
        Task {
            if await store.replyThere(m, text, choice: choice) { text = "" }
            busy = nil
        }
    }
}
