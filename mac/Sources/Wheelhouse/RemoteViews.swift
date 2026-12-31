import SwiftUI

/// Native Mac permission prompt card for a remote Fleet v2 binding (`POST /api/v1/bindings/{b}/answer`).
/// Deduplicates double taps with `PromptTaps`, handles Claude trust dialogs, and renders
/// `stale` ("Look again"), `uncertain` ("Check again" replaying the same nonce), and `unavailable` states.
struct PromptCard: View {
    let ask: RemotePromptAsk
    /// Compact inline form for Inbox rows and MenuBarPanel.
    var row = false
    /// Optional peek handler (opens `PaneSheet` on this binding).
    var onPeek: (() -> Void)? = nil

    @Environment(Store.self) private var store
    @State private var taps = PromptTaps()
    @State private var busy: (choice: RemoteAnswerChoice, optN: Int?)?
    @State private var said: (choice: RemoteAnswerChoice, option: PromptOption?, answered: RemoteAnswered, digest: String)?

    private var changedAfterStale: Bool {
        guard let said else { return false }
        if case .stale = said.answered, said.digest != ask.digest { return true }
        return false
    }

    private var currentOutcome: (choice: RemoteAnswerChoice, option: PromptOption?, answered: RemoteAnswered)? {
        guard let said, said.digest == ask.digest else { return nil }
        return (said.choice, said.option, said.answered)
    }

    private var settled: Bool {
        currentOutcome?.answered.isSettled == true
    }

    var body: some View {
        if row {
            innerContent
        } else {
            Callout(tone: .blocked) {
                innerContent
            }
        }
    }

    @ViewBuilder
    private var innerContent: some View {
        VStack(alignment: .leading, spacing: row ? 5 : 7) {
            if !row {
                HStack(spacing: 6) {
                    Text("\(ask.alias) on \(ask.worker) asks")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(K.text)
                    if ask.isTrustDialog {
                        Chip(text: "Trust folder", color: K.blocked)
                    }
                    if let at = ask.at {
                        Text("· \(ago(at))")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                    Spacer(minLength: 4)
                    if let onPeek {
                        Button("Peek", systemImage: "eye", action: onPeek)
                            .controlSize(.small)
                            .help("Peek at \(ask.alias)'s pane on \(ask.worker)")
                    }
                }
            }

            if changedAfterStale {
                HStack(spacing: 5) {
                    Image(systemName: "arrow.triangle.2.circlepath").foregroundStyle(K.blocked)
                    Text("It changed since you tapped. This is the prompt now: nothing was sent for the last one.")
                        .foregroundStyle(K.text2)
                }
                .font(.system(size: 11.5))
            }

            if !row || ask.prompt.words?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false {
                Text(ask.wordsText)
                    .font(.system(size: row ? 11.5 : 12.5, design: ask.prompt.words?.isEmpty == false ? .monospaced : .default))
                    .foregroundStyle(K.text2)
                    .lineLimit(row ? 3 : 8)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }

            if let outcome = currentOutcome {
                outcomeView(outcome.answered)
            }

            if !settled {
                let options = ask.prompt.options ?? []
                if let outcome = currentOutcome, case .stale = outcome.answered {
                    HStack(spacing: 6) {
                        Button("Look again") {
                            store.reload()
                            Task { await store.runBook.loadLiveRuns(ask.docket) }
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                        if row, let onPeek {
                            Button("Peek", action: onPeek)
                                .buttonStyle(.borderless)
                                .foregroundStyle(K.link)
                                .help("Peek at \(ask.alias)'s pane on \(ask.worker)")
                        }
                    }
                    .controlSize(.small)
                } else if let outcome = currentOutcome, case .uncertain = outcome.answered {
                    HStack(spacing: 6) {
                        Button(busy != nil ? "Checking…" : "Check again") {
                            press(outcome.choice, option: outcome.option, again: true)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                        .disabled(busy != nil)
                        if row, let onPeek {
                            Button("Peek", action: onPeek)
                                .buttonStyle(.borderless)
                                .foregroundStyle(K.link)
                                .help("Peek at \(ask.alias)'s pane on \(ask.worker)")
                        }
                    }
                    .controlSize(.small)
                } else if PromptOption.hasMultiOptions(options) {
                    VStack(alignment: .leading, spacing: 5) {
                        PermissionOptionList(
                            options: options,
                            busyOpt: busy?.optN,
                            disabled: busy != nil,
                            small: row
                        ) { opt in
                            press(opt.isApprove ? .approve : .deny, option: opt)
                        }
                        if row, let onPeek {
                            Button("Peek", action: onPeek)
                                .buttonStyle(.borderless)
                                .font(.system(size: 11.5))
                                .foregroundStyle(K.link)
                                .help("Peek at \(ask.alias)'s pane on \(ask.worker)")
                        }
                    }
                } else {
                    HStack(spacing: 6) {
                        let approveLabel = ask.isTrustDialog ? "Trust & Approve" : "Approve"
                        Button(busy?.choice == .approve ? "Approving…" : approveLabel) {
                            press(.approve)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                        .disabled(busy != nil)

                        Button(busy?.choice == .deny ? "Denying…" : "Deny") {
                            press(.deny)
                        }
                        .disabled(busy != nil)

                        if row, let onPeek {
                            Button("Peek", action: onPeek)
                                .buttonStyle(.borderless)
                                .foregroundStyle(K.link)
                                .help("Peek at \(ask.alias)'s pane on \(ask.worker)")
                        }
                    }
                    .controlSize(.small)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func outcomeView(_ answered: RemoteAnswered) -> some View {
        let color: Color = switch answered {
        case let .confirmed(cleared, _, _): cleared ? K.working : K.blocked
        case .stale, .uncertain: K.blocked
        case .unavailable, .error: K.error
        }
        VStack(alignment: .leading, spacing: 2) {
            Text(answered.headline)
                .font(.system(size: 11.5, weight: .semibold))
                .foregroundStyle(color)
            if let detail = answered.detail {
                Text(detail)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func press(_ choice: RemoteAnswerChoice, option: PromptOption? = nil, again: Bool = false) {
        let nonce = again ? taps.again(ask, choice: choice, option: option) : taps.tap(ask, choice: choice, option: option)
        guard let nonce else { return }
        busy = (choice, option?.n)
        Task {
            let answered = await store.runBook.answerBinding(ask, choice: choice, nonce: nonce, option: option)
            said = (choice, option, answered, ask.digest)
            switch answered {
            case let .confirmed(cleared, headline, _):
                store.toast(headline, error: !cleared)
                store.reload()
                await store.runBook.loadLiveRuns(ask.docket)
            case let .uncertain(headline, _):
                store.toast("\(headline) Look at \(ask.alias)'s pane on \(ask.worker).", error: true)
            case .unavailable:
                store.reload()
                await store.runBook.loadLiveRuns(ask.docket)
            case .stale, .error:
                break
            }
            taps.done()
            busy = nil
        }
    }
}

/// T11 delivery recovery callout shown when an earlier message to a remote binding may have gone in
/// (`binding.blocked_by` or a 502/409 send outcome). Offers Check status and Resolve after inspecting the pane.
struct DeliveryBlock: View {
    let block: RemoteDeliveryBlock
    var onPeek: (() -> Void)? = nil
    let onClear: (String) -> Void

    @Environment(Store.self) private var store
    @State private var busy: String?
    @State private var statusLine: String?

    var body: some View {
        Callout(tone: .blocked) {
            VStack(alignment: .leading, spacing: 6) {
                Text("An earlier message to \(block.alias) on \(block.worker) may have gone in.")
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(K.text)
                Text("Look at its pane, then resolve it to keep messaging. \(statusLine ?? block.words)")
                    .font(.system(size: 12))
                    .foregroundStyle(K.text2)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 6) {
                    if let onPeek {
                        Button("Peek pane", systemImage: "eye", action: onPeek)
                    }
                    if let delivery = block.delivery {
                        Button(busy == "check" ? "Checking…" : "Check status") {
                            check(delivery)
                        }
                        .disabled(busy != nil)

                        Button(busy == "resolve" ? "Resolving…" : "Resolve") {
                            resolve(delivery)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                        .disabled(busy != nil)
                    }
                }
                .controlSize(.small)
            }
        }
    }

    private func check(_ delivery: String) {
        guard busy == nil else { return }
        busy = "check"
        Task {
            let res = await store.runBook.readDelivery(binding: block.binding, delivery: delivery)
            busy = nil
            switch res {
            case let .success(info):
                if !info.blocks {
                    onClear(info.words)
                } else {
                    statusLine = info.words
                }
            case let .failure(err):
                if case let .http(_, msg, _) = err {
                    statusLine = "Reading it failed: \(msg)"
                } else {
                    statusLine = "Reading it failed."
                }
            }
        }
    }

    private func resolve(_ delivery: String) {
        guard busy == nil else { return }
        busy = "resolve"
        Task {
            let res = await store.runBook.resolveDelivery(binding: block.binding, delivery: delivery)
            busy = nil
            switch res {
            case let .success(note):
                let msg = note.map { "Resolved. \($0)" } ?? "Resolved: you can message \(block.alias) again."
                onClear(msg)
            case let .failure(err):
                if case let .http(_, msg, _) = err {
                    statusLine = msg
                } else {
                    statusLine = "Couldn't resolve it. Try again."
                }
            }
        }
    }
}
