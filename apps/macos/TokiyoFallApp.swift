import AppKit
import ApplicationServices
import AVFoundation
import Carbon
import CoreAudio
import Foundation
import Speech
import WebKit

// MARK: - Floating Siri-Style Panel

final class FloatingSiriPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

// MARK: - Native Draggable Views (120Hz WindowServer drag, never blocked by WKWebView)

final class DraggableTitleBarView: NSView {
    override var mouseDownCanMoveWindow: Bool { true }
    override func mouseDown(with event: NSEvent) {
        window?.performDrag(with: event)
    }
}

final class DraggableMiniPillView: NSView {
    override var mouseDownCanMoveWindow: Bool { true }
    override func mouseDown(with event: NSEvent) {
        window?.performDrag(with: event)
    }
}

// MARK: - Click-Through Screen Overlay for Highlights & Click Ripples

final class OverlayCanvasView: NSView {
    struct HighlightBox {
        let rect: CGRect
        let label: String
        let expiresAt: Date
    }

    struct ClickRipple {
        let point: CGPoint
        let label: String
        let startedAt: Date
    }

    private var highlights: [HighlightBox] = []
    private var ripples: [ClickRipple] = []
    private var animTimer: Timer?

    func addHighlight(cgRect: CGRect, label: String, durationMs: Double) {
        guard let screenH = window?.screen?.frame.height ?? NSScreen.main?.frame.height else { return }
        let cocoaRect = CGRect(
            x: cgRect.origin.x,
            y: screenH - cgRect.origin.y - cgRect.height,
            width: cgRect.width,
            height: cgRect.height
        )
        highlights.append(HighlightBox(
            rect: cocoaRect,
            label: label,
            expiresAt: Date().addingTimeInterval(max(0.25, durationMs / 1000.0))
        ))
        ensureTimer()
        needsDisplay = true
    }

    func addRipple(cgPoint: CGPoint, label: String) {
        guard let screenH = window?.screen?.frame.height ?? NSScreen.main?.frame.height else { return }
        let cocoaPt = CGPoint(x: cgPoint.x, y: screenH - cgPoint.y)
        ripples.append(ClickRipple(point: cocoaPt, label: label, startedAt: Date()))
        ensureTimer()
        needsDisplay = true
    }

    private func ensureTimer() {
        guard animTimer == nil else { return }
        animTimer = Timer.scheduledTimer(withTimeInterval: 1.0 / 60.0, repeats: true) { [weak self] t in
            guard let self else { t.invalidate(); return }
            let now = Date()
            self.highlights.removeAll { $0.expiresAt <= now }
            self.ripples.removeAll { now.timeIntervalSince($0.startedAt) > 0.65 }
            self.needsDisplay = true
            if self.highlights.isEmpty && self.ripples.isEmpty {
                t.invalidate()
                self.animTimer = nil
            }
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        super.draw(dirtyRect)
        let now = Date()

        for h in highlights {
            let path = NSBezierPath(roundedRect: h.rect.insetBy(dx: -3, dy: -3), xRadius: 8, yRadius: 8)
            NSColor.systemTeal.withAlphaComponent(0.16).setFill()
            path.fill()
            NSColor.systemTeal.withAlphaComponent(0.92).setStroke()
            path.lineWidth = 2.5
            path.stroke()

            if !h.label.isEmpty {
                let attrs: [NSAttributedString.Key: Any] = [
                    .font: NSFont.systemFont(ofSize: 12, weight: .semibold),
                    .foregroundColor: NSColor.white
                ]
                let text = NSAttributedString(string: " \(h.label) ", attributes: attrs)
                let sz = text.size()
                let badgeRect = CGRect(
                    x: h.rect.minX,
                    y: min(bounds.height - sz.height - 8, h.rect.maxY + 6),
                    width: sz.width + 8,
                    height: sz.height + 4
                )
                NSColor.black.withAlphaComponent(0.75).setFill()
                NSBezierPath(roundedRect: badgeRect, xRadius: 6, yRadius: 6).fill()
                text.draw(at: CGPoint(x: badgeRect.minX + 4, y: badgeRect.minY + 2))
            }
        }

        for r in ripples {
            let age = now.timeIntervalSince(r.startedAt)
            let prog = min(1.0, max(0.0, age / 0.65))
            let radius = CGFloat(10.0 + prog * 36.0)
            let alpha = CGFloat(1.0 - prog)
            let circleRect = CGRect(
                x: r.point.x - radius,
                y: r.point.y - radius,
                width: radius * 2,
                height: radius * 2
            )
            let ring = NSBezierPath(ovalIn: circleRect)
            NSColor(calibratedRed: 0.24, green: 0.90, blue: 1.0, alpha: alpha).setStroke()
            ring.lineWidth = 3.0
            ring.stroke()
        }
    }
}

// MARK: - Modes

enum PanelSizeMode: String {
    case minimized
    case normal
    case expanded

    var size: CGSize {
        switch self {
        case .minimized: return CGSize(width: 268, height: 52)
        case .normal: return CGSize(width: 420, height: 530)
        case .expanded: return CGSize(width: 580, height: 740)
        }
    }
}

enum VoiceMode: String {
    case wake     // Always listening for wake word or during follow-up window
    case always   // Always listening; executes every spoken phrase directly
    case manual   // Mic paused until Option+Shift+Space
}

/// Result of deterministic semantic endpointing for the current partial transcript.
private struct EndpointDecision {
    let hangover: TimeInterval
    let kind: String
    let isFillerOnly: Bool
}

private struct CapturedAudioChunk {
    let monoSamples: [Float]
    let sampleRate: Double
    let rms: Float
    let ch0Rms: Float
    let ch1Rms: Float
}

/// Small lock-protected runtime flags shared between the main thread (recognition,
/// TTS, mode) and the audio capture queue. Never hold the lock while calling out.
private struct VoiceRuntimeFlags {
    var ttsActive = false
    var ttsSuppressUntil = Date.distantPast
    var executing = false
    var finalizeInProgress = false
    var tapGeneration: UInt64 = 0
    var lastBufferAt = Date.distantPast
    var manualMode = false
    var manualArmedUntil = Date.distantPast
    var engineRunning = false
    var captureActive = false
    var segmentHadAudio = false
    var preferOnDevice = false
}

// MARK: - Main Application Controller

final class TokiyoFallController: NSObject, NSApplicationDelegate, WKScriptMessageHandler, WKNavigationDelegate, AVSpeechSynthesizerDelegate {
    private var statusItem: NSStatusItem!
    private var panel: FloatingSiriPanel!
    private var visualView: NSVisualEffectView!
    private var fullContainer: NSView!
    private var miniContainer: DraggableMiniPillView!
    private var miniStatusLabel: NSTextField!
    private var miniDotView: NSView!
    private var webView: WKWebView!
    private var overlayWindow: NSWindow!
    private var overlayView: OverlayCanvasView!
    private var sizeMode: PanelSizeMode = .normal
    private weak var targetExternalApp: NSRunningApplication?

    private var coreProc: Process?
    private var coreStdin: FileHandle?
    private var coreStdoutBuffer = Data()
    private let coreIOQueue = DispatchQueue(label: "com.tokiyofall.core-io")
    private var toggleHotKeyRef: EventHotKeyRef?
    private var voiceHotKeyRef: EventHotKeyRef?

    // Assistant & TTS state
    // Dictation-first default: every spoken phrase is recognized and auto-sent when
    // the thought completes (Always-On). Jarvis (wake word) and Manual stay selectable.
    private var voiceMode: VoiceMode = .always
    private var autoSendVoice = true // Default: smart auto-send on semantic endpoint
    private var draftText = ""
    private var voiceReplyEnabled = true
    private var selectedProvider = "auto"
    private var activeTasks: [String: String] = [:]
    private var taskSeq: UInt64 = 0
    private var isExecuting: Bool { !activeTasks.isEmpty }
    private var lastRamSummary = ""
    private let synthesizer = AVSpeechSynthesizer()
    private var audioConfigObserver: NSObjectProtocol?
    private var micPermissionDenied = false
    private var speechPermissionDenied = false
    private var voicePermissionsReady = false
    private var recognizerUnavailableNotified = false
    private var pendingTranscriptions: [String: (fallback: String, wasManualFollowUp: Bool, timer: Timer)] = [:]

    // Single continuous session: all prompts & follow-ups stay in one session
    // unless the user explicitly resets via `+ New Chat`.
    private var conversationId = "main"

    // Deterministic semantic endpointing lexicons (fast, no network/LLM cost)
    private let endpointFillerWords: Set<String> = [
        "um", "umm", "uh", "uhh", "uhm", "erm", "er", "hmm", "hmmm", "mm", "mhm",
        "ah", "eh", "like", "so", "well", "okay", "ok", "yeah", "yep", "right", "anyway"
    ]
    private let endpointLeadingFillers: Set<String> = [
        "um", "umm", "uh", "uhh", "uhm", "erm", "er", "hmm", "like", "so", "well",
        "okay", "ok", "yeah", "hey", "oh", "please"
    ]
    private let endpointHesitationWords: Set<String> = [
        "um", "umm", "uh", "uhh", "uhm", "erm", "er", "hmm", "hmmm"
    ]
    private let endpointStandaloneCommands: Set<String> = [
        "stop", "cancel", "abort", "mute", "unmute", "pause", "play", "resume",
        "continue", "yes", "no", "nevermind", "quiet", "screenshot", "refresh"
    ]
    // Short ambiguous tokens Apple Speech frequently hallucinates on faint mic hiss;
    // require true vocal SNR or active follow-up before dispatching them.
    private let ambiguousNoiseTokens: Set<String> = [
        "no", "yes", "yeah", "yep", "ok", "okay", "you", "oh", "uh", "um",
        "hmm", "mhm", "play", "continue", "pause", "mute", "refresh"
    ]
    private let endpointPhrasalParticles: Set<String> = [
        "in", "out", "on", "off", "up", "down", "back", "over", "away", "around"
    ]
    private let endpointStrandedWhPreps: Set<String> = [
        "for", "at", "from", "about", "with", "to", "in", "on"
    ]
    private let endpointIncompleteTrailing: Set<String> = [
        // Articles & possessive determiners that cannot end a sentence alone
        "the", "a", "an", "my", "your", "our", "their", "his", "her", "its",
        // Prepositions / conjunctions / connectors
        "to", "for", "with", "from", "into", "onto", "in", "on", "at", "of", "by",
        "about", "as", "and", "or", "but", "so", "because", "then", "than", "if",
        "when", "while", "after", "before", "until", "through", "over", "under", "between",
        // Auxiliaries / light verbs needing a complement
        "is", "are", "was", "were", "be", "been", "being", "am", "can", "could",
        "would", "should", "will", "shall", "may", "might", "must", "do", "does",
        "did", "have", "has", "had", "want", "wanna", "need", "gonna", "going", "trying",
        // Transitive action verbs left dangling without an object
        "open", "close", "click", "press", "type", "write", "search", "find", "show",
        "tell", "ask", "call", "send", "move", "drag", "copy", "paste", "create", "add",
        "remove", "delete", "set", "turn", "switch", "scroll", "select", "launch"
    ]
    private let endpointCommandVerbs: Set<String> = [
        "open", "launch", "start", "close", "quit", "exit", "click", "press", "type",
        "write", "search", "find", "show", "hide", "minimize", "maximize", "fullscreen",
        "switch", "go", "play", "pause", "stop", "mute", "unmute", "turn", "set",
        "create", "add", "remove", "delete", "copy", "paste", "select", "scroll", "take",
        "refresh", "reload", "toggle", "tell", "ask", "send", "reply", "move", "drag",
        "zoom", "screenshot", "check", "read", "fix", "make", "get", "give", "put",
        "let", "call", "book", "order", "buy", "email", "text", "message", "translate",
        "summarize", "explain", "remind", "schedule"
    ]
    private let endpointQuestionStarts: Set<String> = [
        "what", "what's", "whats", "why", "how", "how's", "hows", "when", "where",
        "where's", "wheres", "who", "who's", "whos", "which", "whose", "can", "could",
        "would", "should", "do", "does", "did", "is", "are", "was", "were", "will",
        "have", "has", "had", "may", "might"
    ]

    // Continuous Audio + Adaptive VAD + Semantic Endpointing Speech Engine
    private static func pickBestSpeechRecognizer() -> SFSpeechRecognizer? {
        // Prefer en-US first (broadest macOS Siri dictation compatibility), then system locale.
        let candidates = ["en-US", Locale.current.identifier, "en-IN", "en-GB"]
        for id in candidates {
            if let r = SFSpeechRecognizer(locale: Locale(identifier: id)), r.isAvailable {
                return r
            }
        }
        if let def = SFSpeechRecognizer(), def.isAvailable {
            return def
        }
        return SFSpeechRecognizer(locale: Locale(identifier: "en-US"))
            ?? SFSpeechRecognizer(locale: Locale.current)
            ?? SFSpeechRecognizer()
    }

    private var speechRecognizer: SFSpeechRecognizer? = TokiyoFallController.pickBestSpeechRecognizer()
    private var audioEngine: AVAudioEngine?
    private var speechFloatFormat: AVAudioFormat = AVAudioFormat(
        commonFormat: .pcmFormatFloat32,
        sampleRate: 44100,
        channels: 1,
        interleaved: false
    )!
    private let audioQueue = DispatchQueue(label: "com.tokiyofall.audio-vad")
    private let flagsLock = NSLock()
    private var flags = VoiceRuntimeFlags()

    // audioQueue-owned capture & real-time AGC state
    private let maxPreRollBuffers = 15       // ~0.9-1.5s of immutable pre-onset audio
    private let maxSegmentBuffers = 1500     // kept for fallback replay / WAV export
    private var preRollBuffers: [CapturedAudioChunk] = []
    private var segmentBuffers: [CapturedAudioChunk] = []
    private var noiseFloor: Float = 0.0012
    private var agcGain: Float = 4.0
    private var onsetStreak: Int = 0
    private var segmentActive = false
    private var segmentPeakRms: Float = 0
    private var loggedFirstAudioSample = false
    private var pendingOnsetAwaitingFinalize = false
    private var lastSpeechAt = Date.distantPast
    private var lastTokenUpdateAt = Date.distantPast
    private var segmentStartedAt = Date.distantPast
    private var asrSessionStartedAt = Date.distantPast
    private var currentRequest: SFSpeechAudioBufferRecognitionRequest?
    private var lastMicLevelSent = Date.distantPast
    private var segmentVoicedChunks = 0
    private var pendingTtsSummary: String?

    // main-thread ownership recognition / finalization state
    private var currentTask: SFSpeechRecognitionTask?
    private var currentRecognizer: SFSpeechRecognizer?
    private var currentAttemptId: UInt64 = 0
    private var currentTranscript = ""
    private var carriedTranscript = ""
    private var segmentSeq: UInt64 = 0
    private var segmentFinalizing = false
    private var segmentFinalizeStartedAt = Date.distantPast
    private var segmentFinalizeDeadline = Date.distantPast
    private var segmentRetryCount = 0
    private var segmentRetryScheduled = false
    private var segmentRetryTimer: Timer?
    private var segmentLastAttemptOnDevice = false
    private var preferCloudNext = true
    private var consecutiveSegmentFailures = 0
    private var vadMonitorTimer: Timer?
    private var engineWatchdogTimer: Timer?
    private var finalizeFallbackTimer: Timer?
    private var engineRestartWorkItem: DispatchWorkItem?
    private var lastEngineRestartAt = Date.distantPast
    private var lastEngineErrorCaptionAt = Date.distantPast
    private var followUpUntil = Date.distantPast
    private var manualPushToTalkActive = false
    private var voiceDebugLogURL: URL?

    private func nextTaskId() -> String {
        taskSeq &+= 1
        return "task-\(taskSeq)"
    }

    private func withFlags<T>(_ body: (inout VoiceRuntimeFlags) -> T) -> T {
        flagsLock.lock()
        defer { flagsLock.unlock() }
        return body(&flags)
    }

    private func markTTSActive(_ active: Bool, suppressSeconds: TimeInterval) {
        withFlags { f in
            f.ttsActive = active
            f.ttsSuppressUntil = Date().addingTimeInterval(max(0.0, suppressSeconds))
        }
    }

    private func setFinalizeInProgress(_ finalizing: Bool) {
        withFlags { f in
            f.finalizeInProgress = finalizing
        }
    }

    private func restoreIdleCaptionIfIdle() {
        let capturing = withFlags { $0.captureActive || $0.finalizeInProgress }
        if !isExecuting && !capturing && (currentTask == nil || currentTranscript.isEmpty) {
            resetIdleStatusCaption()
        }
        if voiceReplyEnabled, !capturing, let pending = pendingTtsSummary, !pending.isEmpty {
            pendingTtsSummary = nil
            speakReply(pending)
        }
    }

    private func resetVoiceDebugLog() {
        let url = URL(fileURLWithPath: "/tmp/tokiyofall-voice.log")
        voiceDebugLogURL = url
        let header = "=== TokiyoFall voice log \(Date()) ===\n"
        try? header.data(using: .utf8)?.write(to: url, options: .atomic)
    }

    private func debugLog(_ msg: String) {
        guard let url = voiceDebugLogURL else { return }
        let line = "[\(String(format: "%.3f", Date().timeIntervalSince1970))] \(msg)\n"
        guard let data = line.data(using: .utf8) else { return }
        if let fh = try? FileHandle(forWritingTo: url) {
            fh.seekToEndOfFile()
            fh.write(data)
            fh.closeFile()
        }
    }

    private func startVoiceWatchdog() {
        engineWatchdogTimer?.invalidate()
        engineWatchdogTimer = Timer.scheduledTimer(withTimeInterval: 2.5, repeats: true) { [weak self] _ in
            guard let self else { return }
            if !self.voicePermissionsReady
                || self.voiceMode == .manual
                || self.micPermissionDenied
                || self.speechPermissionDenied
            {
                return
            }
            let engineDead = self.audioEngine == nil || !(self.audioEngine?.isRunning ?? false)
            let staleTap = self.withFlags { f in
                f.engineRunning && f.lastBufferAt != .distantPast && Date().timeIntervalSince(f.lastBufferAt) > 6.0
            }
            if (engineDead || staleTap) && Date().timeIntervalSince(self.lastEngineRestartAt) > 3.0 {
                self.lastEngineRestartAt = Date()
                self.debugLog("watchdog_restart engineDead=\(engineDead) staleTap=\(staleTap)")
                self.stopContinuousAudioEngine()
                self.startContinuousAudioEngine()
            }
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        resetVoiceDebugLog()
        synthesizer.delegate = self
        startVoiceWatchdog()
        captureFrontmostTargetApp()
        NSWorkspace.shared.notificationCenter.addObserver(
            self,
            selector: #selector(externalAppActivated(_:)),
            name: NSWorkspace.didActivateApplicationNotification,
            object: nil
        )
        setupMenuBar()
        setupOverlayWindow()
        setupSiriPanel()
        registerGlobalHotKeys()
        launchRustCore()
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(appDidBecomeActive),
            name: NSApplication.didBecomeActiveNotification,
            object: nil
        )
        // Float the HUD without stealing focus from the user's active app.
        presentPanel(stealFocus: false)

        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { [weak self] in
            self?.ensureVoicePermissionsAndStart()
        }
    }

    private func captureFrontmostTargetApp() {
        if let front = NSWorkspace.shared.frontmostApplication,
           front.bundleIdentifier != Bundle.main.bundleIdentifier {
            targetExternalApp = front
        }
    }

    @objc private func externalAppActivated(_ note: Notification) {
        if let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
           app.bundleIdentifier != Bundle.main.bundleIdentifier {
            targetExternalApp = app
        }
    }

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didStart utterance: AVSpeechUtterance) {
        let estimate = Double(utterance.speechString.count) / 13.0 + 1.2
        markTTSActive(true, suppressSeconds: estimate)
        debugLog("tts_start chars=\(utterance.speechString.count)")
    }

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        handleTTSStopped()
    }

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        handleTTSStopped()
    }

    private func handleTTSStopped() {
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            // A follow-up utterance may already be queued/speaking; only release the
            // microphone guard once the synthesizer is actually quiet.
            guard !self.synthesizer.isSpeaking else { return }
            self.markTTSActive(false, suppressSeconds: 0.35)
            self.debugLog("tts_end")
            self.restoreIdleCaptionIfIdle()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        stopContinuousAudioEngine()
        engineWatchdogTimer?.invalidate()
        engineWatchdogTimer = nil
        sendToCore(["type": "quit"])
        coreProc?.terminate()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag {
            presentPanel()
        }
        return true
    }

    @objc private func appDidBecomeActive() {
        guard panel != nil, panel.isVisible else { return }
        if sizeMode != .minimized {
            panel.makeFirstResponder(webView)
            emitToJS(["type": "focus_input"])
        }
        promptAccessibilityIfNeeded()
    }

    // MARK: Native AppKit UI Setup

    private func setupMenuBar() {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        updateMenuBarTitle(badge: "✦")

        let menu = NSMenu()
        menu.addItem(withTitle: "Show / Hide (⌥Space)", action: #selector(menuToggle), keyEquivalent: "")
        menu.addItem(withTitle: "Listen Now (⌥⇧Space)", action: #selector(menuVoice), keyEquivalent: "")
        menu.addItem(withTitle: "Minimize / Restore Pill", action: #selector(menuToggleMini), keyEquivalent: "")
        menu.addItem(withTitle: "Refresh Status", action: #selector(menuRefresh), keyEquivalent: "r")
        menu.addItem(NSMenuItem.separator())
        menu.addItem(withTitle: "Open Privacy Settings…", action: #selector(menuOpenPrivacy), keyEquivalent: "")
        menu.addItem(withTitle: "Quit TokiyoFall", action: #selector(menuQuit), keyEquivalent: "q")
        statusItem.menu = menu
    }

    private func updateMenuBarTitle(badge: String) {
        statusItem?.button?.title = "\(badge) TokiyoFall"
        statusItem?.button?.font = NSFont.systemFont(ofSize: 13, weight: .semibold)
    }

    private func setupOverlayWindow() {
        let frame = NSScreen.main?.frame ?? CGRect(x: 0, y: 0, width: 1440, height: 900)
        overlayWindow = NSWindow(
            contentRect: frame,
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        overlayWindow.isOpaque = false
        overlayWindow.backgroundColor = .clear
        overlayWindow.ignoresMouseEvents = true
        overlayWindow.level = .screenSaver
        overlayWindow.sharingType = .none
        overlayWindow.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]

        overlayView = OverlayCanvasView(frame: frame)
        overlayWindow.contentView = overlayView
        overlayWindow.orderFrontRegardless()
    }

    private func makeHeaderButton(title: String, frame: CGRect, action: Selector, tooltip: String) -> NSButton {
        let btn = NSButton(frame: frame)
        btn.title = title
        btn.bezelStyle = .texturedRounded
        btn.isBordered = false
        btn.wantsLayer = true
        btn.layer?.backgroundColor = NSColor.white.withAlphaComponent(0.11).cgColor
        btn.layer?.cornerRadius = frame.height / 2.0
        btn.font = NSFont.systemFont(ofSize: 12, weight: .semibold)
        btn.contentTintColor = NSColor.white.withAlphaComponent(0.88)
        btn.target = self
        btn.action = action
        btn.toolTip = tooltip
        return btn
    }

    private func setupSiriPanel() {
        let screen = NSScreen.main?.visibleFrame ?? CGRect(x: 0, y: 0, width: 1440, height: 900)
        let sz = PanelSizeMode.normal.size
        let originX = screen.maxX - sz.width - 18
        let originY = screen.maxY - sz.height - 16
        let panelFrame = CGRect(x: originX, y: originY, width: sz.width, height: sz.height)

        panel = FloatingSiriPanel(
            contentRect: panelFrame,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.isFloatingPanel = true
        panel.becomesKeyOnlyIfNeeded = true
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.isMovableByWindowBackground = true
        panel.sharingType = .none
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]

        visualView = NSVisualEffectView(frame: CGRect(origin: .zero, size: panelFrame.size))
        visualView.autoresizingMask = [.width, .height]
        visualView.material = .hudWindow
        visualView.state = .active
        visualView.appearance = NSAppearance(named: .darkAqua)
        visualView.wantsLayer = true
        visualView.layer?.cornerRadius = 22
        visualView.layer?.masksToBounds = true
        visualView.layer?.borderColor = NSColor.white.withAlphaComponent(0.16).cgColor
        visualView.layer?.borderWidth = 1.0

        // 1. Full Container (Native Draggable Top Bar + WebView below)
        fullContainer = NSView(frame: visualView.bounds)
        fullContainer.autoresizingMask = [.width, .height]

        let headerH: CGFloat = 34
        let titleBar = DraggableTitleBarView(frame: CGRect(x: 0, y: sz.height - headerH, width: sz.width, height: headerH))
        titleBar.autoresizingMask = [.width, .minYMargin]
        titleBar.wantsLayer = true
        titleBar.layer?.backgroundColor = NSColor.black.withAlphaComponent(0.22).cgColor

        let titleLbl = NSTextField(labelWithString: "✦ TokiyoFall  ·  Drag anywhere here")
        titleLbl.frame = CGRect(x: 14, y: 8, width: sz.width - 120, height: 18)
        titleLbl.font = NSFont.systemFont(ofSize: 12, weight: .semibold)
        titleLbl.textColor = NSColor.white.withAlphaComponent(0.85)
        titleLbl.autoresizingMask = [.width]
        titleBar.addSubview(titleLbl)

        let minBtn = makeHeaderButton(
            title: "—",
            frame: CGRect(x: sz.width - 86, y: 6, width: 22, height: 22),
            action: #selector(btnMinimize),
            tooltip: "Minimize to draggable Siri pill"
        )
        minBtn.autoresizingMask = [.minXMargin]

        let expBtn = makeHeaderButton(
            title: "⤢",
            frame: CGRect(x: sz.width - 58, y: 6, width: 22, height: 22),
            action: #selector(btnToggleExpand),
            tooltip: "Expand / Compact"
        )
        expBtn.autoresizingMask = [.minXMargin]

        let closeBtn = makeHeaderButton(
            title: "✕",
            frame: CGRect(x: sz.width - 30, y: 6, width: 22, height: 22),
            action: #selector(btnHide),
            tooltip: "Hide to menu bar (⌥Space)"
        )
        closeBtn.autoresizingMask = [.minXMargin]

        titleBar.addSubview(minBtn)
        titleBar.addSubview(expBtn)
        titleBar.addSubview(closeBtn)
        fullContainer.addSubview(titleBar)

        let cfg = WKWebViewConfiguration()
        cfg.userContentController.add(self, name: "tokiyofall")

        webView = WKWebView(
            frame: CGRect(x: 0, y: 0, width: sz.width, height: sz.height - headerH),
            configuration: cfg
        )
        webView.autoresizingMask = [.width, .height]
        webView.setValue(false, forKey: "drawsBackground")
        webView.navigationDelegate = self

        if let htmlUrl = Bundle.main.url(forResource: "index", withExtension: "html") {
            webView.loadFileURL(htmlUrl, allowingReadAccessTo: htmlUrl.deletingLastPathComponent())
        } else {
            let fallbackUrl = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
                .appendingPathComponent("apps/macos/ui/index.html")
            webView.loadFileURL(fallbackUrl, allowingReadAccessTo: fallbackUrl.deletingLastPathComponent())
        }

        fullContainer.addSubview(webView)
        visualView.addSubview(fullContainer)

        // 2. Native Minimized Draggable Siri Pill Container
        let miniSize = PanelSizeMode.minimized.size
        miniContainer = DraggableMiniPillView(frame: CGRect(origin: .zero, size: miniSize))
        miniContainer.autoresizingMask = [.width, .height]
        miniContainer.isHidden = true

        miniDotView = NSView(frame: CGRect(x: 12, y: 14, width: 24, height: 24))
        miniDotView.wantsLayer = true
        miniDotView.layer?.cornerRadius = 12
        miniDotView.layer?.backgroundColor = NSColor.systemTeal.cgColor
        miniContainer.addSubview(miniDotView)

        miniStatusLabel = NSTextField(labelWithString: "Jarvis listening…")
        miniStatusLabel.frame = CGRect(x: 44, y: 16, width: miniSize.width - 88, height: 20)
        miniStatusLabel.font = NSFont.systemFont(ofSize: 12, weight: .medium)
        miniStatusLabel.textColor = NSColor.white
        miniStatusLabel.lineBreakMode = .byTruncatingTail
        miniContainer.addSubview(miniStatusLabel)

        let restoreBtn = makeHeaderButton(
            title: "⤢",
            frame: CGRect(x: miniSize.width - 34, y: 12, width: 26, height: 28),
            action: #selector(btnRestore),
            tooltip: "Restore TokiyoFall"
        )
        miniContainer.addSubview(restoreBtn)

        visualView.addSubview(miniContainer)
        panel.contentView = visualView
    }

    @objc private func btnMinimize() { setPanelSizeMode(.minimized) }
    @objc private func btnRestore() { setPanelSizeMode(.normal) }
    @objc private func btnToggleExpand() {
        setPanelSizeMode(sizeMode == .expanded ? .normal : .expanded)
    }
    @objc private func btnHide() { panel.orderOut(nil) }

    @objc private func menuToggle() { togglePanel(forceShow: false) }
    @objc private func menuToggleMini() {
        if !panel.isVisible {
            panel.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        }
        setPanelSizeMode(sizeMode == .minimized ? .normal : .minimized)
    }
    @objc private func menuVoice() {
        togglePanel(forceShow: true)
        triggerManualListenNow()
    }
    @objc private func menuRefresh() { sendToCore(["type": "doctor"]) }
    @objc private func menuOpenPrivacy() { openPrivacySettings(pane: "Privacy_Microphone") }
    @objc private func menuQuit() { NSApp.terminate(nil) }

    private func togglePanel(forceShow: Bool) {
        if panel.isVisible && !forceShow {
            panel.orderOut(nil)
        } else {
            presentPanel(stealFocus: true)
        }
    }

    private func presentPanel(stealFocus: Bool = false) {
        if sizeMode == .minimized {
            setPanelSizeMode(.normal)
        }
        if stealFocus {
            panel.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
            panel.makeFirstResponder(webView)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.06) { [weak self] in
                guard let self else { return }
                self.panel.makeFirstResponder(self.webView)
                self.emitToJS(["type": "focus_input"])
            }
        } else {
            panel.orderFrontRegardless()
        }
    }

    /// Ensures the user's real external app (Safari/Chrome/VS Code/etc.) holds macOS
    /// focus before `tokiyofall-core` extracts AXUIElement trees, types, or presses hotkeys.
    private func yieldFocusToTargetApp(then block: @escaping () -> Void) {
        if NSWorkspace.shared.frontmostApplication?.bundleIdentifier == Bundle.main.bundleIdentifier,
           let target = targetExternalApp, !target.isTerminated {
            panel.resignKey()
            target.activate(options: [])
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.04) {
                block()
            }
        } else {
            block()
        }
    }

    private func setPanelSizeMode(_ mode: PanelSizeMode) {
        sizeMode = mode
        let target = mode.size
        let cur = panel.frame
        let screen = (panel.screen ?? NSScreen.main)?.visibleFrame ?? CGRect(x: 0, y: 0, width: 1440, height: 900)

        var newX = cur.maxX - target.width
        var newY = cur.maxY - target.height
        newX = max(screen.minX + 8, min(newX, screen.maxX - target.width - 8))
        newY = max(screen.minY + 8, min(newY, screen.maxY - target.height - 8))

        let newFrame = CGRect(x: newX, y: newY, width: target.width, height: target.height)
        fullContainer.isHidden = (mode == .minimized)
        miniContainer.isHidden = (mode != .minimized)
        visualView.layer?.cornerRadius = (mode == .minimized) ? 26 : 22
        panel.setFrame(newFrame, display: true, animate: true)
        if mode != .minimized {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) { [weak self] in
                guard let self else { return }
                self.panel.makeFirstResponder(self.webView)
                self.emitToJS(["type": "focus_input"])
            }
        }
    }

    // MARK: WKNavigationDelegate

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        panel.makeFirstResponder(webView)
        emitToJS(["type": "voice_mode", "mode": voiceMode.rawValue])
        emitToJS(["type": "focus_input"])
        requestPermissionsIfNeeded()
    }

    /// Nudge macOS (once) to register TokiyoFall.app in the Screen Recording list.
    private func requestPermissionsIfNeeded() {
        let defaults = UserDefaults.standard
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.8) {
            if !CGPreflightScreenCaptureAccess() && !defaults.bool(forKey: "TokiyoFallPromptedScreenV1") {
                defaults.set(true, forKey: "TokiyoFallPromptedScreenV1")
                _ = CGRequestScreenCaptureAccess()
            }
        }
    }

    /// Ask for Accessibility once Screen Recording is in place (or when the app
    /// becomes active after the user returns from System Settings).
    private func promptAccessibilityIfNeeded() {
        let defaults = UserDefaults.standard
        guard !AXIsProcessTrusted(),
              !defaults.bool(forKey: "TokiyoFallPromptedAccessibilityV1"),
              CGPreflightScreenCaptureAccess() else { return }
        defaults.set(true, forKey: "TokiyoFallPromptedAccessibilityV1")
        let opts = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(opts)
    }

    private func openPrivacySettings(pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") {
            NSWorkspace.shared.open(url)
        }
    }

    // MARK: Global Hotkeys (Option+Space toggle, Option+Shift+Space listen now)

    private func registerGlobalHotKeys() {
        var eventSpec = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )
        let selfPtr = Unmanaged.passUnretained(self).toOpaque()
        InstallEventHandler(GetApplicationEventTarget(), { _, event, userData in
            guard let userData, let event else { return noErr }
            var hkID = EventHotKeyID()
            GetEventParameter(
                event,
                EventParamName(kEventParamDirectObject),
                EventParamType(typeEventHotKeyID),
                nil,
                MemoryLayout<EventHotKeyID>.size,
                nil,
                &hkID
            )
            let ctrl = Unmanaged<TokiyoFallController>.fromOpaque(userData).takeUnretainedValue()
            DispatchQueue.main.async {
                if hkID.id == 2 {
                    ctrl.togglePanel(forceShow: true)
                    ctrl.triggerManualListenNow()
                } else {
                    ctrl.togglePanel(forceShow: false)
                }
            }
            return noErr
        }, 1, &eventSpec, selfPtr, nil)

        let hkToggle = EventHotKeyID(signature: OSType(0x544F4B49), id: 1)
        RegisterEventHotKey(49, UInt32(optionKey), hkToggle, GetApplicationEventTarget(), 0, &toggleHotKeyRef)

        let hkVoice = EventHotKeyID(signature: OSType(0x544F4B49), id: 2)
        RegisterEventHotKey(49, UInt32(optionKey | shiftKey), hkVoice, GetApplicationEventTarget(), 0, &voiceHotKeyRef)
    }

    // MARK: Rust Core Subprocess Bridge

    private func resolveCoreBinary() -> String {
        if let bundled = Bundle.main.url(forResource: "tokiyofall-core", withExtension: nil)?.path,
           FileManager.default.isExecutableFile(atPath: bundled) {
            return bundled
        }
        let macOSDir = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/tokiyofall-core").path
        if FileManager.default.isExecutableFile(atPath: macOSDir) {
            return macOSDir
        }
        let localRel = FileManager.default.currentDirectoryPath + "/target/release/tokiyofall"
        if FileManager.default.isExecutableFile(atPath: localRel) {
            return localRel
        }
        return "/usr/local/bin/tokiyofall"
    }

    private func launchRustCore() {
        let binPath = resolveCoreBinary()
        guard FileManager.default.isExecutableFile(atPath: binPath) else {
            emitToJS(["type": "error", "message": "Missing Rust binary at \(binPath)"])
            return
        }

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: binPath)
        proc.arguments = ["assistant-stdio"]
        proc.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser

        var env = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let extra = "\(home)/.opencode/bin:\(home)/.local/bin:\(home)/.npm-global/bin:\(home)/.bun/bin:\(home)/.cargo/bin:/opt/homebrew/bin:/usr/local/bin"
        env["PATH"] = extra + ":" + (env["PATH"] ?? "/usr/bin:/bin")
        proc.environment = env

        let inPipe = Pipe()
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardInput = inPipe
        proc.standardOutput = outPipe
        proc.standardError = errPipe

        coreStdin = inPipe.fileHandleForWriting
        coreProc = proc

        // Drain stderr so the child can never block on a full pipe.
        errPipe.fileHandleForReading.readabilityHandler = { handle in
            let data = handle.availableData
            if data.isEmpty {
                handle.readabilityHandler = nil
                return
            }
            FileHandle.standardError.write(data)
        }

        proc.terminationHandler = { [weak self] p in
            DispatchQueue.main.async {
                guard let self, self.coreProc === p else { return }
                self.activeTasks.removeAll()
                self.withFlags { $0.executing = false }
                self.updateMenuBarTitle(badge: "✦")
                self.updateMiniPill(state: "idle", caption: "Core stopped")
                self.emitToJS([
                    "type": "error",
                    "message": "Core process exited (status \(p.terminationStatus)). Reopen TokiyoFall."
                ])
            }
        }

        outPipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            guard let self, !data.isEmpty else { return }
            self.coreIOQueue.async {
                self.coreStdoutBuffer.append(data)
                while let nl = self.coreStdoutBuffer.firstIndex(of: 0x0A) {
                    let lineData = self.coreStdoutBuffer.subdata(in: 0..<nl)
                    self.coreStdoutBuffer.removeSubrange(0...nl)
                    guard !lineData.isEmpty,
                          let json = try? JSONSerialization.jsonObject(with: lineData) as? [String: Any] else {
                        continue
                    }
                    DispatchQueue.main.async {
                        self.handleCoreEvent(json)
                    }
                }
            }
        }

        do {
            try proc.run()
        } catch {
            emitToJS(["type": "error", "message": "Failed to start Rust core: \(error.localizedDescription)"])
        }
    }

    private func sendToCore(_ obj: [String: Any]) {
        guard let fh = coreStdin,
              let data = try? JSONSerialization.data(withJSONObject: obj) else { return }
        fh.write(data)
        fh.write(Data([0x0A]))
    }

    private func syncExecutionIndicators(fallbackState: String, caption: String) {
        withFlags { $0.executing = isExecuting }
        if activeTasks.count > 1 {
            updateMenuBarTitle(badge: "⚡\(activeTasks.count)")
            updateMiniPill(state: "thinking", caption: "\(activeTasks.count) running · \(caption)")
        } else if isExecuting {
            updateMenuBarTitle(badge: "⚡")
            updateMiniPill(state: fallbackState, caption: caption)
        } else {
            updateMenuBarTitle(badge: "✦")
            updateMiniPill(state: fallbackState, caption: caption)
        }
    }

    private func handleCoreEvent(_ json: [String: Any]) {
        let type = json["type"] as? String ?? ""
        switch type {
        case "ram_status":
            let avail = (json["available_mb"] as? NSNumber)?.intValue ?? 0
            let maxT = (json["max_concurrent_tasks"] as? NSNumber)?.intValue ?? 1
            let act = (json["active_tasks"] as? NSNumber)?.intValue ?? activeTasks.count
            lastRamSummary = "\(avail / 1024).\(abs((avail % 1024) * 10 / 1024)) GB · \(act)/\(maxT)"
            emitToJS(json)
        case "state":
            let tid = json["task_id"] as? String ?? ""
            let st = json["state"] as? String ?? "idle"
            let cap = json["caption"] as? String ?? "Ready"
            if !tid.isEmpty {
                if st == "queued" || st == "thinking" || st == "acting" {
                    activeTasks[tid] = cap
                } else {
                    activeTasks.removeValue(forKey: tid)
                }
            }
            syncExecutionIndicators(fallbackState: st, caption: cap)
            emitToJS(json)
        case "overlay_highlight":
            if let r = json["rect"] as? [String: Any] {
                let rect = CGRect(
                    x: (r["x"] as? NSNumber)?.doubleValue ?? 0,
                    y: (r["y"] as? NSNumber)?.doubleValue ?? 0,
                    width: (r["width"] as? NSNumber)?.doubleValue ?? 40,
                    height: (r["height"] as? NSNumber)?.doubleValue ?? 24
                )
                let label = json["label"] as? String ?? ""
                let dur = (json["duration_ms"] as? NSNumber)?.doubleValue ?? 900
                overlayView.addHighlight(cgRect: rect, label: label, durationMs: dur)
            }
        case "overlay_click":
            let x = (json["x"] as? NSNumber)?.doubleValue ?? 0
            let y = (json["y"] as? NSNumber)?.doubleValue ?? 0
            let label = json["label"] as? String ?? ""
            overlayView.addRipple(cgPoint: CGPoint(x: x, y: y), label: label)
        case "done":
            if let tid = json["task_id"] as? String, !tid.isEmpty {
                activeTasks.removeValue(forKey: tid)
            } else {
                activeTasks.removeAll()
            }
            followUpUntil = Date().addingTimeInterval(10.0)
            syncExecutionIndicators(
                fallbackState: isExecuting ? "thinking" : "idle",
                caption: isExecuting ? "Background task active" : "Ready · Follow-up active"
            )
            emitToJS(json)
            if voiceReplyEnabled, let summary = json["summary"] as? String, !summary.isEmpty {
                speakReply(summary)
            }
        case "transcribed":
            let id = json["id"] as? String ?? ""
            let text = json["text"] as? String ?? ""
            let source = json["source"] as? String ?? ""
            handleTranscribedEvent(id: id, text: text, source: source)
        case "error":
            if let tid = json["task_id"] as? String, !tid.isEmpty {
                activeTasks.removeValue(forKey: tid)
            } else {
                activeTasks.removeAll()
            }
            syncExecutionIndicators(
                fallbackState: isExecuting ? "thinking" : "idle",
                caption: isExecuting ? "Background task active" : "Ready"
            )
            emitToJS(json)
        default:
            emitToJS(json)
        }
    }

    private func updateMiniPill(state: String, caption: String) {
        miniStatusLabel?.stringValue = caption
        let col: NSColor
        switch state {
        case "listening": col = .systemPink
        case "thinking", "acting": col = .systemGreen
        case "paused": col = .systemOrange
        default: col = .systemTeal
        }
        miniDotView?.layer?.backgroundColor = col.cgColor
    }

    private func emitToJS(_ json: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: json),
              let raw = String(data: data, encoding: .utf8) else { return }
        webView?.evaluateJavaScript("window.onTokiyoEvent(\(raw));", completionHandler: nil)
    }

    private func speakReply(_ text: String) {
        let trimmed = String(text.prefix(240))
        guard !trimmed.isEmpty else { return }
        // Never chop off an active user speech segment mid-sentence to speak an old reply;
        // defer TTS until the user finishes speaking.
        if segmentFinalizing || withFlags({ $0.captureActive || $0.finalizeInProgress }) {
            pendingTtsSummary = trimmed
            return
        }
        if synthesizer.isSpeaking {
            synthesizer.stopSpeaking(at: .immediate)
        }
        let utt = AVSpeechUtterance(string: trimmed)
        utt.rate = AVSpeechUtteranceDefaultSpeechRate * 1.12
        // Upper-bound guard; the synthesizer delegate releases it as soon as audio finishes.
        markTTSActive(true, suppressSeconds: Double(trimmed.count) / 13.0 + 1.2)
        synthesizer.speak(utt)
    }

    // MARK: WKScriptMessageHandler (JS -> Native)

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let body = message.body as? [String: Any],
              let action = body["action"] as? String else { return }

        switch action {
        case "prompt":
            let text = body["text"] as? String ?? ""
            let provider = body["provider"] as? String ?? "auto"
            let taskId = body["task_id"] as? String
            selectedProvider = provider
            clearDraftAndStopSegment()
            dispatchPromptToCore(text: text, provider: provider, taskId: taskId)
        case "updateDraft":
            draftText = body["text"] as? String ?? ""
        case "setAutoSend":
            autoSendVoice = body["enabled"] as? Bool ?? false
            resetIdleStatusCaption()
        case "setProvider":
            selectedProvider = body["provider"] as? String ?? "auto"
        case "cancel":
            cancelExecution(taskId: body["task_id"] as? String)
        case "newChat":
            cancelExecution(taskId: nil)
            draftText = ""
            emitToJS(["type": "transcript_draft", "text": ""])
            followUpUntil = Date.distantPast
            startNewConversation()
            updateMiniPill(state: "idle", caption: "New conversation")
            emitToJS(["type": "state", "state": "idle", "provider": "", "model": "", "caption": "New conversation · Ready"])
        case "confirmReply":
            let id = body["id"] as? String ?? ""
            let approved = body["approved"] as? Bool ?? false
            sendToCore(["type": "confirm_reply", "id": id, "approved": approved])
        case "refreshStatus":
            sendToCore(["type": "doctor"])
        case "setVoiceReply":
            voiceReplyEnabled = body["enabled"] as? Bool ?? true
            if !voiceReplyEnabled && synthesizer.isSpeaking {
                synthesizer.stopSpeaking(at: .immediate)
            }
        case "setVoiceMode":
            if let raw = body["mode"] as? String, let mode = VoiceMode(rawValue: raw) {
                setVoiceMode(mode)
            }
        case "toggleMic":
            triggerManualListenNow()
        case "openPrivacy":
            let pane = body["pane"] as? String ?? "Privacy_Microphone"
            openPrivacySettings(pane: pane)
        case "escape":
            panel.orderOut(nil)
        default:
            break
        }
    }

    private func startNewConversation() {
        let previous = conversationId
        conversationId = "main"
        // Explicitly clear history/context while staying on a single session model.
        sendToCore(["type": "end_session", "session_id": previous])
    }

    private func dispatchPromptToCore(text: String, provider: String, taskId: String? = nil) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        pendingTtsSummary = nil
        if isStopPhrase(trimmed) {
            cancelExecution(taskId: nil)
            emitToJS(["type": "done", "summary": "Stopped all tasks.", "provider": "native", "model": "voice"])
            return
        }
        let tid = (taskId?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false)
            ? taskId!.trimmingCharacters(in: .whitespacesAndNewlines)
            : nextTaskId()
        activeTasks[tid] = "Starting…"
        syncExecutionIndicators(fallbackState: "thinking", caption: trimmed)
        let session = conversationId
        yieldFocusToTargetApp { [weak self] in
            self?.sendToCore([
                "type": "prompt",
                "task_id": tid,
                "text": trimmed,
                "provider": provider,
                "auto_approve": false,
                "session_id": session
            ])
        }
    }

    private func cancelExecution(taskId: String?) {
        if let tid = taskId?.trimmingCharacters(in: .whitespacesAndNewlines), !tid.isEmpty {
            activeTasks.removeValue(forKey: tid)
            syncExecutionIndicators(
                fallbackState: isExecuting ? "thinking" : "idle",
                caption: isExecuting ? "Background task active" : "Ready"
            )
            sendToCore(["type": "cancel", "task_id": tid])
            return
        }
        if synthesizer.isSpeaking {
            synthesizer.stopSpeaking(at: .immediate)
        }
        activeTasks.removeAll()
        syncExecutionIndicators(fallbackState: "idle", caption: "Ready")
        sendToCore(["type": "cancel"])
    }

    private func clearDraftAndStopSegment() {
        draftText = ""
        currentAttemptId &+= 1
        segmentSeq &+= 1
        for (_, item) in pendingTranscriptions {
            item.timer.invalidate()
        }
        pendingTranscriptions.removeAll()
        finalizeFallbackTimer?.invalidate()
        finalizeFallbackTimer = nil
        segmentRetryTimer?.invalidate()
        segmentRetryTimer = nil
        segmentRetryScheduled = false
        segmentFinalizing = false
        setFinalizeInProgress(false)
        currentTask?.cancel()
        currentTask = nil
        currentRecognizer = nil
        currentTranscript = ""
        carriedTranscript = ""
        withFlags { f in
            f.captureActive = false
            f.segmentHadAudio = false
        }
        audioQueue.async { [weak self] in
            guard let self else { return }
            self.segmentActive = false
            self.pendingOnsetAwaitingFinalize = false
            self.segmentVoicedChunks = 0
            self.segmentBuffers.removeAll()
            self.preRollBuffers.removeAll()
            self.onsetStreak = 0
            self.currentRequest?.endAudio()
            self.currentRequest = nil
        }
    }

    // MARK: Continuous Jarvis Audio Engine (Always-Warm Native Apple Speech + Smooth 16kHz AGC)

    private func defaultInputDeviceName() -> String {
        var devId = AudioDeviceID(0)
        var propSize = UInt32(MemoryLayout<AudioDeviceID>.size)
        var addr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: 0
        )
        let st1 = AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &propSize, &devId)
        guard st1 == noErr, devId != 0 else { return "Unknown" }

        var nameRef: Unmanaged<CFString>?
        var nameSize = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        var nameAddr = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyDeviceNameCFString,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: 0
        )
        let st2 = AudioObjectGetPropertyData(devId, &nameAddr, 0, nil, &nameSize, &nameRef)
        guard st2 == noErr, let cf = nameRef?.takeUnretainedValue() else { return "Device-\(devId)" }
        return cf as String
    }

    private func setVoiceMode(_ mode: VoiceMode) {
        voiceMode = mode
        withFlags { $0.manualMode = (mode == .manual) }
        emitToJS(["type": "voice_mode", "mode": mode.rawValue])
        if mode == .manual {
            stopContinuousAudioEngine()
            syncExecutionIndicators(fallbackState: isExecuting ? "thinking" : "idle", caption: "Manual voice")
            emitToJS(["type": "state", "state": "idle", "provider": "", "model": "", "caption": "Manual voice · Press ⌥⇧Space to talk"])
        } else {
            ensureVoicePermissionsAndStart()
            resetIdleStatusCaption()
        }
    }

    private func triggerManualListenNow() {
        let arm = Date().addingTimeInterval(15.0)
        followUpUntil = arm
        manualPushToTalkActive = true
        withFlags { $0.manualArmedUntil = arm }

        if audioEngine == nil {
            ensureVoicePermissionsAndStart()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
                guard let self, self.audioEngine != nil else { return }
                self.audioQueue.async { [weak self] in
                    guard let self, !self.segmentActive else { return }
                    self.activateSegmentFromManualOnAudioQueue()
                }
            }
            return
        }
        NSSound(named: NSSound.Name("Tink"))?.play()
        audioQueue.async { [weak self] in
            guard let self else { return }
            if !self.segmentActive {
                self.activateSegmentFromManualOnAudioQueue()
            } else {
                DispatchQueue.main.async {
                    self.finishSpeechSegment()
                }
            }
        }
    }

    private func ensureVoicePermissionsAndStart() {
        let micStatus = AVCaptureDevice.authorizationStatus(for: .audio)
        let speechStatus = SFSpeechRecognizer.authorizationStatus()
        if micStatus == .notDetermined || speechStatus == .notDetermined {
            NSApp.activate(ignoringOtherApps: true)
        }
        AVCaptureDevice.requestAccess(for: .audio) { [weak self] micGranted in
            DispatchQueue.main.async {
                guard let self else { return }
                if !micGranted {
                    self.micPermissionDenied = true
                    self.emitToJS([
                        "type": "voice_error",
                        "message": "Microphone access denied. Enable TokiyoFall in System Preferences -> Privacy -> Microphone.",
                        "pane": "Privacy_Microphone"
                    ])
                    return
                }
                self.micPermissionDenied = false

                SFSpeechRecognizer.requestAuthorization { [weak self] auth in
                    DispatchQueue.main.async {
                        guard let self else { return }
                        if auth != .authorized {
                            self.speechPermissionDenied = true
                            self.emitToJS([
                                "type": "voice_error",
                                "message": "Speech Recognition denied. Enable TokiyoFall in System Preferences -> Privacy -> Speech Recognition.",
                                "pane": "Privacy_SpeechRecognition"
                            ])
                            return
                        }
                        self.speechPermissionDenied = false
                        self.voicePermissionsReady = true
                        self.speechRecognizer = TokiyoFallController.pickBestSpeechRecognizer()
                        self.debugLog("voice_perms_ok locale=\(self.speechRecognizer?.locale.identifier ?? "nil") avail=\(self.speechRecognizer?.isAvailable ?? false) onDevice=\(self.speechRecognizer?.supportsOnDeviceRecognition ?? false)")
                        self.startContinuousAudioEngine()
                    }
                }
            }
        }
    }

    private func startContinuousAudioEngine() {
        if audioEngine != nil { return }
        if speechRecognizer == nil || !(speechRecognizer?.isAvailable ?? false) {
            speechRecognizer = TokiyoFallController.pickBestSpeechRecognizer()
        }
        let recAvailable = speechRecognizer?.isAvailable ?? false
        if !recAvailable && !recognizerUnavailableNotified {
            recognizerUnavailableNotified = true
            debugLog("apple_speech_unavailable_using_vad_whisper locale=\(speechRecognizer?.locale.identifier ?? "nil")")
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let hwFormat = inputNode.inputFormat(forBus: 0)
        guard hwFormat.channelCount > 0, hwFormat.sampleRate > 0 else {
            if Date().timeIntervalSince(lastEngineErrorCaptionAt) > 3.0 {
                lastEngineErrorCaptionAt = Date()
                debugLog("no_audio_input_channels")
                emitToJS(["type": "error", "message": "No active audio input channels detected."])
            }
            return
        }

        loggedFirstAudioSample = false

        let myGen = withFlags { f -> UInt64 in
            f.tapGeneration &+= 1
            f.lastBufferAt = Date()
            return f.tapGeneration
        }

        inputNode.removeTap(onBus: 0)
        inputNode.installTap(onBus: 0, bufferSize: 1024, format: nil) { [weak self] buffer, _ in
            guard let self else { return }
            guard self.withFlags({ $0.tapGeneration == myGen }) else { return }
            self.handleIncomingAudioBuffer(buffer)
        }

        engine.prepare()
        do {
            try engine.start()
        } catch {
            debugLog("engine_start_err=\(error.localizedDescription)")
            emitToJS(["type": "error", "message": "Microphone failed to start: \(error.localizedDescription)"])
            return
        }

        audioEngine = engine
        if let floatFmt = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: hwFormat.sampleRate,
            channels: 1,
            interleaved: false
        ) {
            speechFloatFormat = floatFmt
        }
        withFlags { $0.engineRunning = true }
        let micName = defaultInputDeviceName()
        debugLog("audio_engine_started mic=\"\(micName)\" sr=\(hwFormat.sampleRate) ch=\(hwFormat.channelCount) sfsAvail=\(recAvailable)")
        updateMenuBarTitle(badge: "✦")
        resetIdleStatusCaption()

        if let obs = audioConfigObserver {
            NotificationCenter.default.removeObserver(obs)
        }
        audioConfigObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: engine,
            queue: .main
        ) { [weak self] _ in
            guard let self, self.voiceMode != .manual else { return }
            self.debugLog("audio_config_changed")
            self.stopContinuousAudioEngine()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in
                self?.startContinuousAudioEngine()
            }
        }

        vadMonitorTimer?.invalidate()
        vadMonitorTimer = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { [weak self] _ in
            self?.checkSegmentSilenceTimeout()
        }
    }

    private func stopContinuousAudioEngine() {
        vadMonitorTimer?.invalidate()
        vadMonitorTimer = nil
        finalizeFallbackTimer?.invalidate()
        finalizeFallbackTimer = nil
        segmentRetryTimer?.invalidate()
        segmentRetryTimer = nil
        withFlags { f in
            f.tapGeneration &+= 1
            f.engineRunning = false
            f.captureActive = false
            f.finalizeInProgress = false
        }
        if let obs = audioConfigObserver {
            NotificationCenter.default.removeObserver(obs)
            audioConfigObserver = nil
        }

        if let engine = audioEngine {
            engine.stop()
            engine.inputNode.removeTap(onBus: 0)
        }
        audioEngine = nil

        audioQueue.async { [weak self] in
            self?.preRollBuffers.removeAll()
            self?.segmentBuffers.removeAll()
            self?.segmentActive = false
            self?.onsetStreak = 0
            self?.currentRequest?.endAudio()
            self?.currentRequest = nil
        }
        currentTask?.cancel()
        currentTask = nil
    }

    private func handleIncomingAudioBuffer(_ rawBuffer: AVAudioPCMBuffer) {
        // Deep-copy, DC-remove, and pick strongest channel synchronously inside CoreAudio tap.
        let chunk = captureAudioChunk(rawBuffer)
        let rms = chunk.rms

        audioQueue.async { [weak self] in
            guard let self else { return }

            if !self.loggedFirstAudioSample {
                self.loggedFirstAudioSample = true
                // Bootstrap true DC-free idle floor conservatively instead of freezing at 0.005
                self.noiseFloor = min(0.006, max(0.00025, rms))
                self.debugLog(
                    "first_audio_sample rms=\(String(format: "%.5f", rms)) ch0=\(String(format: "%.5f", chunk.ch0Rms)) ch1=\(String(format: "%.5f", chunk.ch1Rms)) floor=\(String(format: "%.5f", self.noiseFloor)) frames=\(chunk.monoSamples.count) sr=\(chunk.sampleRate)"
                )
            }

            let now = Date()
            let ttsActive = self.withFlags { f in
                f.lastBufferAt = now
                return f.ttsActive || now < f.ttsSuppressUntil
            } || self.synthesizer.isSpeaking

            let clampedFloor = min(0.010, max(0.00025, self.noiseFloor))
            let onsetThreshold: Float = ttsActive
                ? max(0.045, clampedFloor * 5.0)
                : max(0.0018, clampedFloor * 2.15)
            let sustainThreshold: Float = max(0.0013, clampedFloor * 1.65)

            // Gentle lookahead-capped gain ONLY on real speech (never alias or clip vowels).
            if !ttsActive && rms >= sustainThreshold {
                let targetGain = min(8.0, 0.16 / max(rms, 0.0012))
                self.agcGain = max(1.0, self.agcGain * 0.65 + targetGain * 0.35)
            } else if !self.segmentActive {
                self.agcGain = max(1.0, min(3.0, self.agcGain * 0.85 + 1.2 * 0.15))
            }

            let aboveFloor = max(0, rms - clampedFloor * 1.15)
            let normLevel = min(1.0, aboveFloor / max(clampedFloor * 4.0, 0.004))
            if now.timeIntervalSince(self.lastMicLevelSent) >= 0.06 {
                self.lastMicLevelSent = now
                DispatchQueue.main.async {
                    self.emitToJS(["type": "mic_level", "level": ttsActive ? 0.0 : normLevel])
                }
            }

            if !ttsActive {
                if !self.segmentActive {
                    self.preRollBuffers.append(chunk)
                    if self.preRollBuffers.count > self.maxPreRollBuffers {
                        self.preRollBuffers.removeFirst(self.preRollBuffers.count - self.maxPreRollBuffers)
                    }
                } else if let req = self.currentRequest,
                          let buf = self.buildSpeechFloatBuffer(chunk.monoSamples, sampleRate: chunk.sampleRate, gain: self.agcGain) {
                    req.append(buf)
                }
            }

            // If finalization grace (0.35s) is in flight and the user resumes speaking,
            // stitch seamlessly instead of cutting them off mid-breath!
            if !self.segmentActive && self.withFlags({ $0.finalizeInProgress }) && !ttsActive && rms >= sustainThreshold {
                self.segmentActive = true
                self.lastSpeechAt = now
                self.segmentVoicedChunks += 1
                self.segmentBuffers.append(chunk)
                self.withFlags { f in
                    f.finalizeInProgress = false
                    f.captureActive = true
                }
                DispatchQueue.main.async { [weak self] in
                    guard let self else { return }
                    self.segmentFinalizing = false
                    self.finalizeFallbackTimer?.invalidate()
                    self.finalizeFallbackTimer = nil
                    self.debugLog("resumed_during_finalize rms=\(String(format: "%.5f", rms))")
                    if self.currentTask == nil, let rec = self.speechRecognizer, rec.isAvailable {
                        self.replayBufferedSegment(recognizer: rec, forceOnDevice: rec.supportsOnDeviceRecognition && !self.preferCloudNext, preserveTranscript: true)
                    }
                }
                return
            }

            if !self.segmentActive {
                if rms < onsetThreshold {
                    if !ttsActive && rms < max(0.0025, clampedFloor * 1.4) {
                        let nextFloor = rms < self.noiseFloor
                            ? (self.noiseFloor * 0.88 + rms * 0.12)
                            : (self.noiseFloor * 0.985 + rms * 0.015)
                        self.noiseFloor = min(0.010, max(0.00025, nextFloor))
                    }
                    self.onsetStreak = 0
                } else {
                    self.onsetStreak += 1
                    let needed = ttsActive ? 4 : (rms >= max(0.0022, clampedFloor * 2.4) ? 1 : 2)
                    if self.onsetStreak >= needed {
                        self.onsetStreak = 0
                        if ttsActive {
                            self.preRollBuffers.removeAll()
                            DispatchQueue.main.async {
                                if self.synthesizer.isSpeaking {
                                    self.synthesizer.stopSpeaking(at: .immediate)
                                }
                            }
                        }
                        self.debugLog("voice_onset rms=\(String(format: "%.5f", rms)) floor=\(String(format: "%.5f", clampedFloor)) gain=\(String(format: "%.1f", self.agcGain)) ch0=\(String(format: "%.5f", chunk.ch0Rms)) ch1=\(String(format: "%.5f", chunk.ch1Rms))")
                        self.segmentPeakRms = rms
                        self.beginSpeechSegmentOnAudioQueue()
                    }
                }
            } else {
                self.segmentBuffers.append(chunk)
                if self.segmentBuffers.count > self.maxSegmentBuffers {
                    self.segmentBuffers.removeFirst(self.segmentBuffers.count - self.maxSegmentBuffers)
                }
                if rms > self.segmentPeakRms {
                    self.segmentPeakRms = rms
                }
                if rms >= sustainThreshold {
                    self.lastSpeechAt = now
                    self.segmentVoicedChunks += 1
                    self.withFlags { $0.segmentHadAudio = true }
                }
            }
        }
    }

    private func activateSegmentFromManualOnAudioQueue() {
        segmentPeakRms = preRollBuffers.reduce(0) { max($0, $1.rms) }
        beginSpeechSegmentOnAudioQueue()
    }

    private func activateSegmentFromAsrOnAudioQueue(now: Date) {
        if !segmentActive {
            segmentActive = true
            segmentStartedAt = now
            lastSpeechAt = now
            lastTokenUpdateAt = now
            let preRoll = preRollBuffers
            preRollBuffers.removeAll()
            segmentBuffers = preRoll
            segmentPeakRms = max(segmentPeakRms, preRoll.reduce(0) { max($0, $1.rms) })
            withFlags { f in
                f.captureActive = true
                f.segmentHadAudio = true
                f.finalizeInProgress = false
            }
        } else {
            lastTokenUpdateAt = now
            lastSpeechAt = now
        }
    }

    private func beginSpeechSegmentOnAudioQueue() {
        segmentActive = true
        segmentVoicedChunks = 1
        let now = Date()
        lastSpeechAt = now
        lastTokenUpdateAt = now
        segmentStartedAt = now

        let preRoll = preRollBuffers
        preRollBuffers.removeAll()
        segmentBuffers = preRoll
        segmentPeakRms = max(segmentPeakRms, preRoll.reduce(0) { max($0, $1.rms) })

        let recognizer = speechRecognizer
        let canStreamApple = (recognizer?.isAvailable ?? false)
        withFlags { f in
            f.captureActive = true
            f.segmentHadAudio = true
            f.finalizeInProgress = false
        }

        if canStreamApple, let rec = recognizer {
            let useOnDevice = rec.supportsOnDeviceRecognition && !preferCloudNext
            let req = makeRecognitionRequest(forceOnDevice: useOnDevice)
            // Feed tight 0.5s pre-roll so syllable 0 is present without priming silence hiss timeouts.
            for chunk in preRoll.suffix(5) {
                if let buf = buildSpeechFloatBuffer(chunk.monoSamples, sampleRate: chunk.sampleRate, gain: min(4.0, agcGain)) {
                    req.append(buf)
                }
            }
            currentRequest = req
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.carriedTranscript = ""
                self.segmentRetryCount = 0
                self.segmentLastAttemptOnDevice = useOnDevice
                self.asrSessionStartedAt = Date()
                self.attachRecognitionTask(req: req, recognizer: rec, preserveTranscript: false)
            }
        } else {
            currentRequest = nil
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.finalizeFallbackTimer?.invalidate()
                self.currentTask?.cancel()
                self.currentTask = nil
                self.currentTranscript = ""
                self.carriedTranscript = ""
                self.segmentSeq &+= 1
                self.updateMiniPill(state: "listening", caption: "Listening…")
                self.emitToJS(["type": "state", "state": "listening", "provider": "", "model": "", "caption": "Listening…"])
            }
        }
    }

    private func makeRecognitionRequest(forceOnDevice: Bool) -> SFSpeechAudioBufferRecognitionRequest {
        let req = SFSpeechAudioBufferRecognitionRequest()
        req.shouldReportPartialResults = true
        req.taskHint = .dictation
        if forceOnDevice {
            if #available(macOS 10.15, *) {
                req.requiresOnDeviceRecognition = true
            }
        }
        return req
    }

    private func attachRecognitionTask(
        req: SFSpeechAudioBufferRecognitionRequest,
        recognizer: SFSpeechRecognizer,
        preserveTranscript: Bool = false
    ) {
        finalizeFallbackTimer?.invalidate()
        segmentRetryTimer?.invalidate()
        segmentRetryScheduled = false
        segmentFinalizing = false
        currentTask?.cancel()
        currentTask = nil
        currentRecognizer = recognizer
        if !preserveTranscript {
            currentTranscript = ""
            carriedTranscript = ""
        }
        segmentSeq &+= 1
        currentAttemptId &+= 1
        let mySeq = segmentSeq

        if !preserveTranscript {
            updateMiniPill(state: "listening", caption: "Listening…")
            emitToJS(["type": "state", "state": "listening", "provider": "", "model": "", "caption": "Listening…"])
        }

        currentTask = recognizer.recognitionTask(with: req) { [weak self] result, error in
            guard let self else { return }
            DispatchQueue.main.async {
                guard mySeq == self.segmentSeq else { return }
                if let res = result {
                    self.consecutiveSegmentFailures = 0
                    let segText = res.bestTranscription.formattedString
                    let fullText = self.joinDraft(self.carriedTranscript, segText)
                    if fullText != self.currentTranscript {
                        if self.currentTranscript.isEmpty && !fullText.isEmpty {
                            self.debugLog("asr_first_partial=\"\(fullText)\"")
                        }
                        self.currentTranscript = fullText
                        let now = Date()
                        self.audioQueue.async {
                            self.activateSegmentFromAsrOnAudioQueue(now: now)
                        }
                        let preview = self.combinedDraftPreview(segment: fullText)
                        let decision = self.analyzeEndpoint(fullText)
                        self.updateMiniPill(state: "listening", caption: preview)
                        self.emitToJS([
                            "type": "transcript_partial",
                            "text": preview,
                            "segment": fullText,
                            "endpoint": decision.kind
                        ])
                    }
                    if res.isFinal {
                        if self.segmentFinalizing {
                            self.commitCompletedSegment(seq: mySeq)
                        } else {
                            self.audioQueue.async { [weak self] in
                                guard let self else { return }
                                let stillTalking = self.segmentActive
                                    && Date().timeIntervalSince(self.lastSpeechAt) < 1.25
                                DispatchQueue.main.async {
                                    guard mySeq == self.segmentSeq else { return }
                                    if stillTalking {
                                        if self.segmentRetryCount < 2 {
                                            self.segmentRetryCount += 1
                                            self.carriedTranscript = self.currentTranscript
                                            let useOnDevice = recognizer.supportsOnDeviceRecognition && !self.preferCloudNext
                                            self.replayBufferedSegment(
                                                recognizer: recognizer,
                                                forceOnDevice: useOnDevice,
                                                preserveTranscript: true
                                            )
                                        } else {
                                            // Keep recording `segmentBuffers` passively until silence settles!
                                            self.currentTask?.cancel()
                                            self.currentTask = nil
                                            self.audioQueue.async { [weak self] in
                                                self?.currentRequest?.endAudio()
                                                self?.currentRequest = nil
                                            }
                                        }
                                    } else {
                                        self.commitCompletedSegment(seq: mySeq)
                                    }
                                }
                            }
                        }
                    }
                } else if let err = error {
                    let curTrimmed = self.currentTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
                    let captureActive = self.withFlags { $0.captureActive }
                    self.debugLog("asr_error onDevice=\(self.segmentLastAttemptOnDevice) captureActive=\(captureActive) textEmpty=\(curTrimmed.isEmpty) err=\(err.localizedDescription)")
                    // Always alternate on-device vs cloud Siri backend on error instead of getting stuck
                    self.preferCloudNext = self.segmentLastAttemptOnDevice

                    if self.segmentFinalizing {
                        self.commitCompletedSegment(seq: mySeq)
                        return
                    }

                    self.audioQueue.async { [weak self] in
                        guard let self else { return }
                        let stillTalking = self.segmentActive
                            && Date().timeIntervalSince(self.lastSpeechAt) < 1.35
                        DispatchQueue.main.async {
                            guard mySeq == self.segmentSeq else { return }
                            if stillTalking {
                                if self.segmentRetryCount < 2 {
                                    self.segmentRetryCount += 1
                                    self.carriedTranscript = self.currentTranscript
                                    let useOnDevice = recognizer.supportsOnDeviceRecognition && !self.preferCloudNext
                                    let altRec = (useOnDevice
                                        ? recognizer
                                        : (SFSpeechRecognizer(locale: Locale(identifier: "en-US")) ?? recognizer))
                                    self.replayBufferedSegment(
                                        recognizer: altRec,
                                        forceOnDevice: altRec.supportsOnDeviceRecognition && !self.preferCloudNext,
                                        preserveTranscript: true
                                    )
                                } else {
                                    // Stop retrying Apple mid-sentence, keep recording full audio until user stops!
                                    self.currentTask?.cancel()
                                    self.currentTask = nil
                                    self.audioQueue.async { [weak self] in
                                        self?.currentRequest?.endAudio()
                                        self?.currentRequest = nil
                                    }
                                }
                                return
                            }
                            self.commitCompletedSegment(seq: mySeq)
                        }
                    }
                }
            }
        }
    }

    private func replayBufferedSegment(
        recognizer: SFSpeechRecognizer,
        forceOnDevice: Bool = false,
        preserveTranscript: Bool = false
    ) {
        audioQueue.async { [weak self] in
            guard let self else { return }
            let replay = preserveTranscript ? Array(self.segmentBuffers.suffix(8)) : self.segmentBuffers
            self.currentRequest?.endAudio()
            let req = self.makeRecognitionRequest(forceOnDevice: forceOnDevice)
            for chunk in replay {
                if let buf = self.buildSpeechFloatBuffer(chunk.monoSamples, sampleRate: chunk.sampleRate, gain: min(4.0, self.agcGain)) {
                    req.append(buf)
                }
            }
            if !self.segmentActive {
                req.endAudio()
            }
            self.currentRequest = self.segmentActive ? req : nil
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.segmentLastAttemptOnDevice = forceOnDevice
                self.asrSessionStartedAt = Date()
                if preserveTranscript {
                    self.currentTranscript = self.carriedTranscript
                }
                self.attachRecognitionTask(req: req, recognizer: recognizer, preserveTranscript: preserveTranscript)
            }
        }
    }

    /// Deterministic semantic turn detection: classifies the partial transcript to
    /// decide how long a pause must last before the utterance is considered complete.
    /// - Short direct commands / standalone commands send fast (~0.55-0.6s).
    /// - Questions and punctuated complete sentences settle quickly (~0.9-1.0s).
    /// - Trailing fragments ("open the", "search for", "and") wait much longer (~2.8s)
    ///   so mid-sentence thinking pauses don't cut the user off.
    /// - Fillers ("um", "uh", "like") are recognized so they can be discarded.
    private func analyzeEndpoint(_ transcript: String) -> EndpointDecision {
        let trimmed = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        let lower = trimmed.lowercased()
        if lower.isEmpty {
            return EndpointDecision(hangover: 0.9, kind: "empty", isFillerOnly: false)
        }
        let words = lower
            .split(whereSeparator: { $0.isWhitespace })
            .map { $0.trimmingCharacters(in: CharacterSet.punctuationCharacters) }
            .filter { !$0.isEmpty }
        if words.isEmpty {
            return EndpointDecision(hangover: 1.0, kind: "empty", isFillerOnly: false)
        }
        if isFillerOnlyUtterance(trimmed) {
            return EndpointDecision(hangover: 1.2, kind: "filler", isFillerOnly: true)
        }
        if words.count == 1 && endpointStandaloneCommands.contains(words[0]) {
            let hang: TimeInterval = ["stop", "cancel", "abort"].contains(words[0]) ? 0.45 : 0.78
            return EndpointDecision(hangover: hang, kind: "command", isFillerOnly: false)
        }

        // Ignore leading hesitation/filler words when judging the shape of the utterance.
        var content = words[...]
        while let first = content.first, endpointLeadingFillers.contains(first), content.count > 1 {
            content = content.dropFirst()
        }
        let contentWords = Array(content)
        let first = contentWords.first ?? words[0]
        let prev = contentWords.count >= 2 ? contentWords[contentWords.count - 2] : ""
        let last = contentWords.last ?? words[words.count - 1]

        let endsComma = lower.hasSuffix(",") || lower.hasSuffix("，")
        let endsEllipsis = lower.hasSuffix("...") || lower.hasSuffix("…")
        let endsQuestion = lower.hasSuffix("?") || lower.hasSuffix("？")
        let endsTerminal = endsQuestion || lower.hasSuffix(".") || lower.hasSuffix("!")
            || lower.hasSuffix("。")

        // Phrasal verb commands like "zoom in", "turn volume up", "turn it on", "scroll down"
        // are complete commands even though they end in a particle.
        let isPhrasalCommand = endpointCommandVerbs.contains(first)
            && contentWords.count >= 2
            && contentWords.count <= 6
            && endpointPhrasalParticles.contains(last)
            && !["the", "a", "an"].contains(prev)
        if isPhrasalCommand {
            return EndpointDecision(hangover: 0.55, kind: "command", isFillerOnly: false)
        }

        // Wh-questions with a stranded preposition ("what is this for", "who is it from")
        // are grammatically complete in spoken English.
        let isWhStrandedQuestion = endpointQuestionStarts.contains(first)
            && contentWords.count >= 3
            && endpointStrandedWhPreps.contains(last)
        if isWhStrandedQuestion {
            return EndpointDecision(hangover: 0.82, kind: "question", isFillerOnly: false)
        }

        if endpointIncompleteTrailing.contains(last) || endsComma || endsEllipsis {
            return EndpointDecision(hangover: 2.5, kind: "incomplete", isFillerOnly: false)
        }
        if endpointHesitationWords.contains(last) {
            return EndpointDecision(hangover: 2.1, kind: "hesitation", isFillerOnly: false)
        }
        if endpointCommandVerbs.contains(first), contentWords.count >= 2 {
            return EndpointDecision(hangover: 0.85, kind: "command", isFillerOnly: false)
        }
        if endsQuestion || (contentWords.count >= 3 && endpointQuestionStarts.contains(first)) {
            return EndpointDecision(hangover: 1.15, kind: "question", isFillerOnly: false)
        }
        if endsTerminal {
            return EndpointDecision(hangover: 1.05, kind: "complete", isFillerOnly: false)
        }
        if contentWords.count >= 8 {
            return EndpointDecision(hangover: 1.30, kind: "sentence", isFillerOnly: false)
        }
        return EndpointDecision(hangover: 1.45, kind: "phrase", isFillerOnly: false)
    }

    /// Removes leading filler words ("um, open Safari"), inline hesitation
    /// sounds ("open uh Safari"), and trailing hesitation sounds from a completed
    /// utterance so commands hit fast Tier-0 parsing and composer text stays clean.
    private func cleanSpokenText(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return trimmed }
        var words = trimmed.split(whereSeparator: { $0.isWhitespace }).map(String.init)
        let stripSet = CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines)
        while words.count > 1 {
            let norm = words[0].lowercased().trimmingCharacters(in: stripSet)
            if endpointLeadingFillers.contains(norm) {
                words.removeFirst()
            } else {
                break
            }
        }
        while words.count > 1 {
            let norm = words[words.count - 1].lowercased().trimmingCharacters(in: stripSet)
            if endpointHesitationWords.contains(norm) {
                words.removeLast()
            } else {
                break
            }
        }
        if words.count > 2 {
            let filtered = words.filter { word in
                let norm = word.lowercased().trimmingCharacters(in: stripSet)
                return !endpointHesitationWords.contains(norm)
            }
            if !filtered.isEmpty {
                words = filtered
            }
        }
        return words.joined(separator: " ")
    }

    private func isFillerOnlyUtterance(_ raw: String) -> Bool {
        let cleaned = raw
            .lowercased()
            .trimmingCharacters(in: CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines))
        if cleaned.isEmpty { return true }
        let phrases: Set<String> = [
            "you know", "i mean", "sort of", "kind of", "you know what i mean", "or something"
        ]
        if phrases.contains(cleaned) { return true }
        let words = cleaned.split(whereSeparator: { $0.isWhitespace }).map(String.init)
        return !words.isEmpty && words.allSatisfy { endpointFillerWords.contains($0) }
    }

    private func checkSegmentSilenceTimeout() {
        let snapshotText = currentTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
        let hasTokens = !snapshotText.isEmpty && !isFillerOnlyUtterance(snapshotText)
        let decision = analyzeEndpoint(snapshotText)
        let hangover = decision.hangover
        let tokenFreezeTimeout = hangover + 0.90
        let manualWaitEmptyGrace: TimeInterval = manualPushToTalkActive ? 3.5 : hangover

        audioQueue.async { [weak self] in
            guard let self, self.segmentActive else { return }
            let now = Date()
            let silenceSinceEnergy = now.timeIntervalSince(self.lastSpeechAt)
            let silenceSinceToken = now.timeIntervalSince(self.lastTokenUpdateAt)
            let totalElapsed = now.timeIntervalSince(self.segmentStartedAt)

            let requiredQuiet = hasTokens ? hangover : manualWaitEmptyGrace
            let acousticAndSemanticSettled = silenceSinceEnergy >= requiredQuiet && silenceSinceToken >= requiredQuiet
            let tokensFrozen = hasTokens && silenceSinceToken >= tokenFreezeTimeout
            if acousticAndSemanticSettled || tokensFrozen || totalElapsed >= 28.0 {
                DispatchQueue.main.async {
                    self.finishSpeechSegment()
                }
            }
        }
    }

    private func finishSpeechSegment() {
        segmentFinalizing = true
        setFinalizeInProgress(true)
        audioQueue.async { [weak self] in
            self?.segmentActive = false
            self?.currentRequest?.endAudio()
            self?.currentRequest = nil
        }
        let mySeq = segmentSeq
        emitToJS(["type": "mic_level", "level": 0.0])

        finalizeFallbackTimer?.invalidate()
        finalizeFallbackTimer = Timer.scheduledTimer(withTimeInterval: 0.38, repeats: false) { [weak self] _ in
            self?.commitCompletedSegment(seq: mySeq)
        }
    }

    private func commitCompletedSegment(seq: UInt64) {
        guard seq == segmentSeq else { return }
        segmentSeq &+= 1
        segmentFinalizing = false
        setFinalizeInProgress(false)
        finalizeFallbackTimer?.invalidate()
        finalizeFallbackTimer = nil
        withFlags { f in
            f.captureActive = false
            f.segmentHadAudio = false
        }

        let appleRaw = cleanSpokenText(currentTranscript)
        let manualFollowUp = manualPushToTalkActive
        manualPushToTalkActive = false
        currentTranscript = ""
        carriedTranscript = ""
        currentTask?.cancel()
        currentTask = nil
        emitToJS(["type": "mic_level", "level": 0.0])

        audioQueue.async { [weak self] in
            guard let self else { return }
            self.segmentActive = false
            self.currentRequest = nil
            let captured = self.segmentBuffers
            let voicedChunks = self.segmentVoicedChunks
            let peakRms = self.segmentPeakRms
            let floorSnap = self.noiseFloor
            let duration = Date().timeIntervalSince(self.segmentStartedAt)
            self.segmentBuffers.removeAll()
            self.segmentVoicedChunks = 0
            self.segmentPeakRms = 0

            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.handleCapturedSegmentOnMain(
                    appleRaw: appleRaw,
                    pcmBuffers: captured,
                    voicedChunks: voicedChunks,
                    peakRms: peakRms,
                    ambientFloor: floorSnap,
                    duration: duration,
                    wasManualFollowUp: manualFollowUp
                )
            }
        }
    }

    private func handleCapturedSegmentOnMain(
        appleRaw: String,
        pcmBuffers: [CapturedAudioChunk],
        voicedChunks: Int,
        peakRms: Float,
        ambientFloor: Float,
        duration: TimeInterval,
        wasManualFollowUp: Bool
    ) {
        let snr = peakRms / max(ambientFloor, 0.00025)
        let appleWords = appleRaw.split(whereSeparator: { $0.isWhitespace })
        let singleWordNorm = appleRaw.lowercased().trimmingCharacters(in: CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines))
        let inFollowUpWindow = wasManualFollowUp
            || !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || Date() < followUpUntil

        let sampleRate = max(1.0, pcmBuffers.first?.sampleRate ?? 44100.0)
        let totalSrcFrames = pcmBuffers.reduce(0) { $0 + $1.monoSamples.count }
        let srcSeconds = Double(totalSrcFrames) / sampleRate

        // Reject only sub-220ms clicks or sub-threshold ambient noise with no Apple Speech text
        if appleRaw.isEmpty && (srcSeconds < 0.22 || peakRms < max(0.0016, ambientFloor * 1.6)) {
            debugLog("ignored_short_transient voiced=\(voicedChunks) secs=\(String(format: "%.2f", srcSeconds)) peak=\(String(format: "%.5f", peakRms))")
            restoreIdleCaptionIfIdle()
            return
        }
        if appleWords.count == 1
            && ambiguousNoiseTokens.contains(singleWordNorm)
            && !inFollowUpWindow
            && peakRms < 0.0032
            && snr < 1.85
        {
            debugLog("ignored_noise_token=\"\(appleRaw)\" peak=\(String(format: "%.5f", peakRms)) floor=\(String(format: "%.5f", ambientFloor)) snr=\(String(format: "%.2f", snr))")
            restoreIdleCaptionIfIdle()
            return
        }

        // Immediate 0ms reflexes for Stop/Clear or short confident 1-2 word Apple Speech hits
        if !appleRaw.isEmpty && (isStopPhrase(appleRaw) || isClearDraftPhrase(appleRaw)) {
            processCompletedSpokenText(appleRaw, wasManualFollowUp: wasManualFollowUp)
            return
        }
        if appleWords.count >= 1 && appleWords.count <= 2 && analyzeEndpoint(appleRaw).kind == "command" {
            debugLog("fast_apple_command=\"\(appleRaw)\" peak=\(String(format: "%.5f", peakRms)) snr=\(String(format: "%.2f", snr))")
            processCompletedSpokenText(appleRaw, wasManualFollowUp: wasManualFollowUp)
            return
        }

        // Convert captured active-channel Float samples -> anti-aliased normalized 16kHz Mono WAV
        // when Apple Speech came back empty on sustained speech OR on multi-word phrases.
        let hasSpokenSignal = peakRms >= max(0.0018, ambientFloor * 1.65)
        let shouldRefineWithWhisper = !pcmBuffers.isEmpty
            && srcSeconds >= 0.32
            && hasSpokenSignal
            && (appleRaw.isEmpty || appleWords.count >= 3)

        if shouldRefineWithWhisper, let coreIn = coreStdin {
            let wavId = "utt-\(UUID().uuidString.prefix(8))"
            let wavUrl = URL(fileURLWithPath: "/tmp/tokiyofall-\(wavId).wav")
            if writeWav16kMono(pcmBuffers, to: wavUrl) {
                let caption = appleRaw.isEmpty ? "Transcribing…" : "\"\(appleRaw)\" · verifying…"
                syncExecutionIndicators(fallbackState: "listening", caption: caption)
                emitToJS(["type": "state", "state": "listening", "provider": "", "model": "", "caption": caption])

                let timer = Timer.scheduledTimer(withTimeInterval: 3.5, repeats: false) { [weak self] _ in
                    self?.handleTranscribedEvent(id: wavId, text: appleRaw, source: "timeout-fallback")
                }
                pendingTranscriptions[wavId] = (fallback: appleRaw, wasManualFollowUp: wasManualFollowUp, timer: timer)

                let hint = "TokiyoFall, OpenCode, Safari, Chrome, Gmail, GitHub, Spotify, Terminal"
                if let data = try? JSONSerialization.data(withJSONObject: [
                    "type": "transcribe",
                    "id": wavId,
                    "wav_path": wavUrl.path,
                    "fallback_text": appleRaw,
                    "prompt_hint": hint
                ]) {
                    coreIn.write(data)
                    coreIn.write(Data([0x0A]))
                    debugLog("whisper_req id=\(wavId) secs=\(String(format: "%.2f", srcSeconds)) voiced=\(voicedChunks) peak=\(String(format: "%.5f", peakRms)) snr=\(String(format: "%.2f", snr)) apple=\"\(appleRaw)\"")
                    return
                }
            }
        }

        if !appleRaw.isEmpty {
            debugLog("apple_commit=\"\(appleRaw)\" peak=\(String(format: "%.5f", peakRms)) snr=\(String(format: "%.2f", snr))")
            processCompletedSpokenText(appleRaw, wasManualFollowUp: wasManualFollowUp)
        } else {
            restoreIdleCaptionIfIdle()
        }
    }

    private func handleTranscribedEvent(id: String, text: String, source: String) {
        guard let pending = pendingTranscriptions.removeValue(forKey: id) else { return }
        pending.timer.invalidate()
        let cleaned = cleanSpokenText(text.trimmingCharacters(in: .whitespacesAndNewlines))
        let chosen = cleaned.isEmpty ? pending.fallback : cleaned
        debugLog("whisper_done id=\(id) src=\(source) chosen=\"\(chosen)\"")
        if chosen.isEmpty {
            resetIdleStatusCaption()
            return
        }
        processCompletedSpokenText(chosen, wasManualFollowUp: pending.wasManualFollowUp)
    }

    private func writeWav16kMono(_ chunks: [CapturedAudioChunk], to url: URL) -> Bool {
        guard let first = chunks.first, first.sampleRate > 0 else { return false }
        let srcRate = first.sampleRate
        var mono = [Float]()
        mono.reserveCapacity(chunks.reduce(0) { $0 + $1.monoSamples.count })
        for c in chunks {
            mono.append(contentsOf: c.monoSamples)
        }
        let count = mono.count
        guard count > 100 else { return false }

        // Remove DC offset and compute peak amplitude
        var sum: Float = 0
        for s in mono { sum += s }
        let mean = sum / Float(count)
        var peak: Float = 0
        for i in 0..<count {
            let v = mono[i] - mean
            mono[i] = v
            let av = abs(v)
            if av > peak { peak = av }
        }

        // Smooth automatic gain normalization so low-gain laptop mic speech becomes crisp
        // for Whisper, preceded by a gentle 5-tap zero-phase low-pass filter to eliminate decimation aliasing.
        let gain: Float = peak >= 0.0008 ? min(64.0, 0.72 / peak) : 1.0
        var filtered = mono
        if count > 4 {
            for i in 2..<(count - 2) {
                filtered[i] = 0.1 * mono[i - 2] + 0.2 * mono[i - 1] + 0.4 * mono[i] + 0.2 * mono[i + 1] + 0.1 * mono[i + 2]
            }
        }

        let step = srcRate / 16000.0
        let outCount = max(1, Int(Double(count - 1) / step))
        var pcmBytes = Data(capacity: outCount * 2)
        for j in 0..<outCount {
            let pos = Double(j) * step
            let i0 = min(count - 1, Int(pos))
            let i1 = min(count - 1, i0 + 1)
            let frac = Float(pos - Double(i0))
            let s = (filtered[i0] + frac * (filtered[i1] - filtered[i0])) * gain * 32767.0
            let clamped = Int16(max(-32767.0, min(32767.0, s)))
            var le = clamped.littleEndian
            pcmBytes.append(Data(bytes: &le, count: 2))
        }
        guard !pcmBytes.isEmpty else { return false }

        debugLog("wav_ready sr=\(Int(srcRate)) chSamples=\(count) outSamples=\(outCount) srcPeak=\(String(format: "%.4f", peak)) gain=\(String(format: "%.1f", gain))")

        let dataSize = UInt32(pcmBytes.count)
        let riffSize = UInt32(36 + pcmBytes.count)
        var wav = Data(capacity: 44 + pcmBytes.count)
        func appendLE32(_ v: UInt32) {
            var le = v.littleEndian
            wav.append(Data(bytes: &le, count: 4))
        }
        func appendLE16(_ v: UInt16) {
            var le = v.littleEndian
            wav.append(Data(bytes: &le, count: 2))
        }
        wav.append("RIFF".data(using: .ascii)!)
        appendLE32(riffSize)
        wav.append("WAVEfmt ".data(using: .ascii)!)
        appendLE32(16)
        appendLE16(1)
        appendLE16(1)
        appendLE32(16000)
        appendLE32(32000)
        appendLE16(2)
        appendLE16(16)
        wav.append("data".data(using: .ascii)!)
        appendLE32(dataSize)
        wav.append(pcmBytes)

        do {
            try wav.write(to: url, options: .atomic)
            return true
        } catch {
            return false
        }
    }

    private func processCompletedSpokenText(_ rawInput: String, wasManualFollowUp: Bool) {
        let raw = cleanSpokenText(rawInput)
        guard !raw.isEmpty else {
            resetIdleStatusCaption()
            return
        }

        // Pure hesitation/filler ("um", "uh", "you know") is never a command: ignore it.
        if isFillerOnlyUtterance(raw) {
            resetIdleStatusCaption()
            return
        }

        if isStopPhrase(raw) {
            draftText = ""
            emitToJS(["type": "transcript_draft", "text": ""])
            cancelExecution(taskId: nil)
            emitToJS(["type": "done", "summary": "Stopped all tasks.", "provider": "native", "model": "voice"])
            return
        }

        if isClearDraftPhrase(raw) {
            draftText = ""
            emitToJS(["type": "transcript_draft", "text": ""])
            resetIdleStatusCaption()
            return
        }

        let now = Date()
        let hasActiveDraft = !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let inFollowUp = wasManualFollowUp || hasActiveDraft || (now < followUpUntil)

        var acceptedText: String?
        if voiceMode == .always || inFollowUp {
            acceptedText = stripWakeWord(from: raw) ?? raw
        } else if let afterWake = stripWakeWord(from: raw) {
            NSSound(named: NSSound.Name("Tink"))?.play()
            togglePanel(forceShow: true)
            if afterWake.isEmpty {
                followUpUntil = Date().addingTimeInterval(20.0)
                updateMiniPill(state: "listening", caption: "Yes? Speak command…")
                emitToJS(["type": "state", "state": "listening", "provider": "", "model": "", "caption": "Yes? Speak command…"])
                return
            }
            acceptedText = afterWake
        }

        let cleanedAccepted = acceptedText.map { cleanSpokenText($0) }
        guard let spoken = cleanedAccepted, !spoken.isEmpty else {
            resetIdleStatusCaption()
            return
        }
        // After wake-word stripping the remainder can still be pure filler ("hey tokiyo um").
        if isFillerOnlyUtterance(spoken) {
            resetIdleStatusCaption()
            return
        }

        let combined = joinDraft(draftText, spoken)
        if autoSendVoice {
            let cleaned = stripSendTrigger(from: combined) ?? combined
            let decision = analyzeEndpoint(cleaned)
            let looksUnfinished = decision.kind == "incomplete" || decision.kind == "hesitation"
            if looksUnfinished && !cleaned.isEmpty {
                // Smart hold: even after the extended wait, a dangling fragment
                // ("open the", "search for") is kept as a draft instead of firing
                // a broken command. The user can finish speaking or press ↵.
                draftText = cleaned
                followUpUntil = Date().addingTimeInterval(25.0)
                updateMiniPill(state: "idle", caption: "Draft: \(cleaned)")
                emitToJS(["type": "transcript_draft", "text": cleaned])
                emitToJS([
                    "type": "state", "state": "idle", "provider": "", "model": "",
                    "caption": "Draft: \(cleaned) · keep speaking or press ↵ to send"
                ])
                return
            }
            draftText = ""
            if !cleaned.isEmpty {
                executeRecognizedVoiceCommand(cleaned)
            } else {
                resetIdleStatusCaption()
            }
            return
        }

        // Default "Here you go" mode: hold accumulated speech in composer until trigger or Enter/↑
        if let readyToSend = stripSendTrigger(from: combined) {
            draftText = ""
            if readyToSend.isEmpty {
                emitToJS(["type": "transcript_draft", "text": ""])
                resetIdleStatusCaption()
            } else {
                NSSound(named: NSSound.Name("Tink"))?.play()
                executeRecognizedVoiceCommand(readyToSend)
            }
        } else {
            draftText = combined
            followUpUntil = Date().addingTimeInterval(25.0)
            updateMiniPill(state: "idle", caption: "Draft: \(combined)")
            emitToJS(["type": "transcript_draft", "text": combined])
            let cap = "Draft ready · Say \"here you go\" or press ↵ to send"
            emitToJS(["type": "state", "state": "idle", "provider": "", "model": "", "caption": cap])
        }
    }

    private func combinedDraftPreview(segment: String) -> String {
        let segClean = stripWakeWord(from: segment) ?? segment
        return joinDraft(draftText, segClean)
    }

    private func joinDraft(_ existing: String, _ addition: String) -> String {
        let a = existing.trimmingCharacters(in: .whitespacesAndNewlines)
        let b = addition.trimmingCharacters(in: .whitespacesAndNewlines)
        if a.isEmpty { return b }
        if b.isEmpty { return a }
        return "\(a) \(b)"
    }

    private func isClearDraftPhrase(_ text: String) -> Bool {
        let norm = text.lowercased().trimmingCharacters(in: CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines))
        return ["clear", "clear text", "scratch that", "reset text"].contains(norm)
    }

    private func stripSendTrigger(from raw: String) -> String? {
        let triggers = [
            "here you go", "here we go", "there you go",
            "go ahead", "send it"
        ]
        let lower = raw.lowercased().trimmingCharacters(in: CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines))
        for trig in triggers {
            if lower == trig {
                return ""
            }
            if lower.hasSuffix(" " + trig) || lower.hasSuffix("," + trig) || lower.hasSuffix(", " + trig) {
                if let range = raw.lowercased().range(of: trig, options: .backwards) {
                    return raw[..<range.lowerBound]
                        .trimmingCharacters(in: CharacterSet(charactersIn: ",.:;!? "))
                }
            }
        }
        return nil
    }

    private func executeRecognizedVoiceCommand(_ cmd: String) {
        followUpUntil = Date().addingTimeInterval(10.0)
        let tid = nextTaskId()
        emitToJS(["type": "voice_command", "task_id": tid, "text": cmd, "provider": selectedProvider])
        dispatchPromptToCore(text: cmd, provider: selectedProvider, taskId: tid)
    }

    private func resetIdleStatusCaption() {
        let sendHint = autoSendVoice ? "Auto: Smart" : "Draft: say \"here you go\""
        let cap: String
        if !draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            cap = sendHint
        } else if isExecuting {
            cap = activeTasks.count > 1 ? "\(activeTasks.count) background tasks running" : "Background task running"
        } else {
            switch voiceMode {
            case .wake:
                cap = (Date() < followUpUntil)
                    ? "Follow-up · \(sendHint)"
                    : "Jarvis listening · \(sendHint)"
            case .always:
                cap = "Always-On · \(sendHint)"
            case .manual:
                cap = "Manual · Press ⌥⇧Space to talk"
            }
        }
        syncExecutionIndicators(fallbackState: isExecuting ? "thinking" : "idle", caption: cap)
        if !isExecuting {
            emitToJS(["type": "state", "state": "idle", "provider": "", "model": "", "caption": cap])
        }
    }

    private func isStopPhrase(_ text: String) -> Bool {
        let norm = text.lowercased().trimmingCharacters(in: CharacterSet.punctuationCharacters.union(.whitespacesAndNewlines))
        return ["stop", "cancel", "abort", "never mind", "nevermind", "be quiet", "quiet", "shut up"].contains(norm)
    }

    private func stripWakeWord(from raw: String) -> String? {
        let wakePrefixes = [
            "hey tokiyo", "hey tokyo", "hey toki", "ok tokiyo", "ok tokyo",
            "hey jarvis", "ok jarvis", "hey assistant", "hey skydive",
            "tokiyo", "tokyo", "toki", "jarvis", "skydive", "computer"
        ]
        let lower = raw.lowercased()
        for wake in wakePrefixes {
            if lower == wake { return "" }
            if lower.hasPrefix(wake + " ") || lower.hasPrefix(wake + ",") {
                let idx = raw.index(raw.startIndex, offsetBy: wake.count)
                return raw[idx...].trimmingCharacters(in: CharacterSet(charactersIn: ",.:;!? "))
            }
        }
        for wake in wakePrefixes {
            if let range = lower.range(of: wake) {
                return raw[range.upperBound...].trimmingCharacters(in: CharacterSet(charactersIn: ",.:;!? "))
            }
        }
        return nil
    }

    /// Native sample-rate mono Float32 buffer with synchronous lookahead peak limiting
    /// (zero decimation aliasing, zero square-wave overdrive clipping for Apple Speech).
    private func buildSpeechFloatBuffer(_ samples: [Float], sampleRate: Double, gain: Float) -> AVAudioPCMBuffer? {
        let count = samples.count
        guard count > 0, sampleRate > 0 else { return nil }
        let fmt = (speechFloatFormat.sampleRate == sampleRate)
            ? speechFloatFormat
            : (AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: sampleRate, channels: 1, interleaved: false) ?? speechFloatFormat)

        var chunkPeak: Float = 0
        for s in samples {
            let a = abs(s)
            if a > chunkPeak { chunkPeak = a }
        }
        let peakSafeCap: Float = chunkPeak > 0.0005 ? (0.72 / chunkPeak) : 6.0
        let effectiveGain = max(1.0, min(gain, peakSafeCap, 8.0))

        guard let pcm = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(count)),
              let dst = pcm.floatChannelData else {
            return nil
        }
        pcm.frameLength = AVAudioFrameCount(count)
        let outPtr = dst[0]
        for i in 0..<count {
            outPtr[i] = max(-0.98, min(0.98, samples[i] * effectiveGain))
        }
        return pcm
    }

    private func captureAudioChunk(_ buffer: AVAudioPCMBuffer) -> CapturedAudioChunk {
        let n = Int(buffer.frameLength)
        let sr = max(1.0, buffer.format.sampleRate)
        guard n > 0 else {
            return CapturedAudioChunk(monoSamples: [], sampleRate: sr, rms: 0, ch0Rms: 0, ch1Rms: 0)
        }

        let channels = max(1, Int(buffer.format.channelCount))
        var mono = [Float](repeating: 0, count: n)
        var ch0Rms: Float = 0
        var ch1Rms: Float = 0
        var bestRms: Float = 0

        if let floatChannels = buffer.floatChannelData {
            if buffer.format.isInterleaved || channels == 1 {
                let ptr = floatChannels[0]
                var mean0: Float = 0
                var mean1: Float = 0
                for i in 0..<n {
                    mean0 += ptr[buffer.format.isInterleaved ? i * channels : i]
                    if channels > 1 {
                        mean1 += ptr[i * channels + 1]
                    }
                }
                mean0 /= Float(n)
                mean1 /= Float(n)
                var sum0: Float = 0
                var sum1: Float = 0
                for i in 0..<n {
                    let s0 = ptr[buffer.format.isInterleaved ? i * channels : i] - mean0
                    sum0 += s0 * s0
                    if channels > 1 {
                        let s1 = ptr[i * channels + 1] - mean1
                        sum1 += s1 * s1
                    }
                }
                ch0Rms = sqrt(sum0 / Float(n))
                ch1Rms = channels > 1 ? sqrt(sum1 / Float(n)) : 0
                let useCh1 = channels > 1 && ch1Rms > ch0Rms * 1.15
                let chosenMean = useCh1 ? mean1 : mean0
                bestRms = max(ch0Rms, ch1Rms)
                for i in 0..<n {
                    mono[i] = ptr[buffer.format.isInterleaved ? (i * channels + (useCh1 ? 1 : 0)) : i] - chosenMean
                }
            } else {
                // Non-interleaved stereo/multi-channel Float32: subtract per-channel DC bias first,
                // then pick the channel with strongest active vocal energy.
                var chMeans = [Float](repeating: 0, count: channels)
                var chRms = [Float](repeating: 0, count: channels)
                for c in 0..<channels {
                    let ptr = floatChannels[c]
                    var m: Float = 0
                    for i in 0..<n { m += ptr[i] }
                    m /= Float(n)
                    chMeans[c] = m
                    var sum: Float = 0
                    for i in 0..<n {
                        let d = ptr[i] - m
                        sum += d * d
                    }
                    chRms[c] = sqrt(sum / Float(n))
                }
                ch0Rms = chRms[0]
                ch1Rms = channels > 1 ? chRms[1] : 0
                var bestCh = 0
                for c in 0..<channels {
                    if chRms[c] > bestRms {
                        bestRms = chRms[c]
                        bestCh = c
                    }
                }
                let srcPtr = floatChannels[bestCh]
                let bestMean = chMeans[bestCh]
                for i in 0..<n {
                    mono[i] = srcPtr[i] - bestMean
                }
            }
            return CapturedAudioChunk(monoSamples: mono, sampleRate: sr, rms: bestRms, ch0Rms: ch0Rms, ch1Rms: ch1Rms)
        }

        if let intChannels = buffer.int16ChannelData {
            let scale: Float = 1.0 / 32768.0
            let ptr = intChannels[0]
            var mean: Float = 0
            for i in 0..<n { mean += Float(ptr[i]) * scale }
            mean /= Float(n)
            var sum: Float = 0
            for i in 0..<n {
                let s = Float(ptr[i]) * scale - mean
                mono[i] = s
                sum += s * s
            }
            ch0Rms = sqrt(sum / Float(n))
            return CapturedAudioChunk(monoSamples: mono, sampleRate: sr, rms: ch0Rms, ch0Rms: ch0Rms, ch1Rms: 0)
        }

        return CapturedAudioChunk(monoSamples: mono, sampleRate: sr, rms: 0, ch0Rms: 0, ch1Rms: 0)
    }
}

// MARK: - App Entrypoint

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let delegate = TokiyoFallController()
app.delegate = delegate
app.run()
