import AppKit
import AVKit

/// Where a bundled ffmpeg would live; the core also checks Homebrew,
/// MacPorts and PATH.
enum MediaTools {
    static let dirs: [String] = [
        Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers").path,
        Bundle.main.resourceURL?.path
    ].compactMap { $0 }
}

/// The built-in player: an AVPlayer window with AirPlay and DLNA pickers.
/// The Rust core serves the file (converted when the player or receiver
/// wouldn't take it) at a LAN-reachable URL, which is what lets an AirPlay
/// or DLNA device fetch it.
@MainActor
final class PlayerWindow: NSObject, NSWindowDelegate {
    private let session: NeoTorrentSession
    private let torrentID: UInt64
    private let fileIndex: UInt32
    private let onClose: () -> Void

    private let window: NSWindow
    private let player = AVPlayer()
    private let playerView = AVPlayerView()
    private let spinner = NSProgressIndicator()
    private let message = NSTextField(wrappingLabelWithString: "")

    private var playback: Playback?
    /// Least processing to ask the core for; raised when playback fails.
    private var level: PlaybackKind = .direct
    private var prepareTask: Task<Void, Never>?
    private var observations: [NSKeyValueObservation] = []
    private var failureObserver: NSObjectProtocol?
    private var awake: NSObjectProtocol?
    private var closed = false

    // DLNA: the renderer plays the stream itself; this window becomes its remote.
    private let castButton = NSButton()
    private let castPanel = NSStackView()
    private let castName = NSTextField(labelWithString: "")
    private let castPlayPause = NSButton()
    private let castSlider = NSSlider()
    private let castTime = NSTextField(labelWithString: "")
    private var castToken: String?
    private var castLocation: String?
    private var castPosition: Double = 0
    private var castPollTask: Task<Void, Never>?

    init(session: NeoTorrentSession, torrentID: UInt64, fileIndex: UInt32, title: String, onClose: @escaping () -> Void) {
        self.session = session
        self.torrentID = torrentID
        self.fileIndex = fileIndex
        self.onClose = onClose
        window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 960, height: 540),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        super.init()

        window.title = title
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.backgroundColor = .black
        window.collectionBehavior = [.fullScreenPrimary]
        window.contentMinSize = NSSize(width: 320, height: 180)
        window.center()
        window.setFrameAutosaveName("Player")

        player.allowsExternalPlayback = true
        playerView.player = player
        playerView.controlsStyle = .floating
        playerView.showsFullScreenToggleButton = true
        playerView.allowsPictureInPicturePlayback = true

        let routePicker = AVRoutePickerView(frame: NSRect(x: 0, y: 0, width: 40, height: 28))
        routePicker.player = player
        routePicker.isRoutePickerButtonBordered = false
        castButton.image = NSImage(systemSymbolName: "tv", accessibilityDescription: "DLNA")
        castButton.isBordered = false
        castButton.target = self
        castButton.action = #selector(showCastMenu)
        let pickers = NSStackView(views: [castButton, routePicker])
        pickers.spacing = 4
        pickers.edgeInsets = NSEdgeInsets(top: 0, left: 0, bottom: 0, right: 8)
        pickers.frame = NSRect(x: 0, y: 0, width: 84, height: 28)
        let accessory = NSTitlebarAccessoryViewController()
        accessory.view = pickers
        accessory.layoutAttribute = .trailing
        window.addTitlebarAccessoryViewController(accessory)

        spinner.style = .spinning
        spinner.appearance = NSAppearance(named: .darkAqua)
        message.textColor = .white
        message.alignment = .center
        message.isHidden = true

        castName.textColor = .white
        castName.font = .systemFont(ofSize: 17, weight: .semibold)
        castTime.textColor = .secondaryLabelColor
        castTime.font = .monospacedDigitSystemFont(ofSize: 12, weight: .regular)
        castPlayPause.isBordered = false
        castPlayPause.contentTintColor = .white
        castPlayPause.symbolConfiguration = .init(pointSize: 28, weight: .regular)
        castPlayPause.target = self
        castPlayPause.action = #selector(toggleCastPlayback)
        castSlider.isContinuous = false
        castSlider.target = self
        castSlider.action = #selector(castSliderMoved)
        castPanel.orientation = .vertical
        castPanel.spacing = 14
        castPanel.appearance = NSAppearance(named: .darkAqua)
        castPanel.setViews([castName, castPlayPause, castSlider, castTime], in: .center)
        castPanel.isHidden = true
        castSlider.widthAnchor.constraint(equalToConstant: 360).isActive = true

        let content = NSView()
        for view in [playerView, spinner, message, castPanel] {
            view.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(view)
        }
        NSLayoutConstraint.activate([
            playerView.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            playerView.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            playerView.topAnchor.constraint(equalTo: content.topAnchor),
            playerView.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            spinner.centerXAnchor.constraint(equalTo: content.centerXAnchor),
            spinner.centerYAnchor.constraint(equalTo: content.centerYAnchor),
            message.centerXAnchor.constraint(equalTo: content.centerXAnchor),
            message.centerYAnchor.constraint(equalTo: content.centerYAnchor),
            message.widthAnchor.constraint(lessThanOrEqualTo: content.widthAnchor, constant: -80),
            castPanel.centerXAnchor.constraint(equalTo: content.centerXAnchor),
            castPanel.centerYAnchor.constraint(equalTo: content.centerYAnchor)
        ])
        window.contentView = content

        // The Mac has to keep serving the stream while an AirPlay receiver
        // plays it, even with nothing happening on its own screen.
        awake = ProcessInfo.processInfo.beginActivity(
            options: .idleSystemSleepDisabled,
            reason: "Playing video"
        )
        window.makeKeyAndOrderFront(nil)
        prepare(resumingAt: nil)
    }

    func close() {
        window.close()
    }

    func windowWillClose(_ notification: Notification) {
        guard !closed else { return }
        closed = true
        prepareTask?.cancel()
        endCast()
        unload()
        if let awake { ProcessInfo.processInfo.endActivity(awake) }
        awake = nil
        onClose()
    }

    /// Ask the core for a playable URL and start it.
    private func prepare(resumingAt time: CMTime?) {
        spinner.startAnimation(nil)
        spinner.isHidden = false
        message.isHidden = true
        let (session, torrentID, fileIndex, level) = (session, torrentID, fileIndex, level)
        prepareTask = Task {
            do {
                let playback = try await session.startPlayback(
                    id: torrentID,
                    fileIndex: fileIndex,
                    toolDirs: MediaTools.dirs,
                    atLeast: level
                )
                guard !closed, let url = URL(string: playback.url) else {
                    session.stopPlayback(token: playback.token)
                    return
                }
                self.playback = playback
                load(url, resumingAt: time)
            } catch {
                guard !closed else { return }
                show(error: errorDetail(error))
            }
        }
    }

    private func load(_ url: URL, resumingAt time: CMTime?) {
        let item = AVPlayerItem(url: url)
        observations = [
            item.observe(\.status) { [weak self] _, _ in
                Task { @MainActor in self?.itemStatusChanged() }
            },
            item.observe(\.presentationSize) { [weak self] _, _ in
                Task { @MainActor in self?.fitWindowToVideo() }
            }
        ]
        failureObserver = NotificationCenter.default.addObserver(
            forName: AVPlayerItem.failedToPlayToEndTimeNotification,
            object: item,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in self?.playbackFailed() }
        }
        player.replaceCurrentItem(with: item)
        if let time {
            player.seek(to: time)
        }
        player.play()
    }

    private func unload() {
        observations.removeAll()
        if let failureObserver { NotificationCenter.default.removeObserver(failureObserver) }
        failureObserver = nil
        player.replaceCurrentItem(with: nil)
        if let playback { session.stopPlayback(token: playback.token) }
        playback = nil
    }

    private func itemStatusChanged() {
        switch player.currentItem?.status {
        case .readyToPlay:
            spinner.stopAnimation(nil)
            spinner.isHidden = true
        case .failed:
            playbackFailed()
        default:
            break
        }
    }

    /// The stream didn't play in the form it was served: try the next
    /// heavier conversion from where playback stopped.
    private func playbackFailed() {
        guard !closed, let playback, let item = player.currentItem else { return }
        let detail = item.error?.localizedDescription ?? "Playback failed."
        let position = item.currentTime()
        // A missing final segment isn't worth restarting for.
        if item.duration.isNumeric, item.duration.seconds - position.seconds < 10, position.seconds > 0 {
            return
        }
        unload()
        switch playback.kind {
        case .direct: level = .remux
        case .remux: level = .transcode
        case .transcode:
            show(error: detail)
            return
        }
        prepare(resumingAt: position.isNumeric && position.seconds > 1 ? position : nil)
    }

    private func show(error: String) {
        spinner.stopAnimation(nil)
        spinner.isHidden = true
        message.stringValue = error
        message.isHidden = false
    }

    // MARK: - DLNA

    @objc private func showCastMenu() {
        castButton.isEnabled = false
        let session = session
        Task {
            let targets = (try? await session.castTargets(waitMs: 1500)) ?? []
            castButton.isEnabled = true
            guard !closed else { return }
            let menu = NSMenu()
            for target in targets {
                let item = NSMenuItem(title: target.name, action: #selector(castTargetChosen(_:)), keyEquivalent: "")
                item.target = self
                item.representedObject = target
                item.state = target.location == castLocation ? .on : .off
                menu.addItem(item)
            }
            if targets.isEmpty {
                menu.addItem(NSMenuItem(title: "No Devices", action: nil, keyEquivalent: ""))
            }
            if castToken != nil {
                menu.addItem(.separator())
                let stop = NSMenuItem(title: "Stop", action: #selector(stopCastChosen), keyEquivalent: "")
                stop.target = self
                menu.addItem(stop)
            }
            menu.popUp(positioning: nil, at: NSPoint(x: 0, y: castButton.bounds.height + 4), in: castButton)
        }
    }

    @objc private func castTargetChosen(_ sender: NSMenuItem) {
        guard let target = sender.representedObject as? CastTarget, target.location != castLocation else { return }
        // Carry on from wherever playback is now, here or on another device.
        let position = castToken != nil ? castPosition : player.currentTime().seconds
        endCast()
        player.pause()
        playerView.isHidden = true
        message.isHidden = true
        spinner.isHidden = false
        spinner.startAnimation(nil)
        castLocation = target.location
        let (session, torrentID, fileIndex) = (session, torrentID, fileIndex)
        Task {
            do {
                let token = try await session.cast(
                    id: torrentID,
                    fileIndex: fileIndex,
                    toolDirs: MediaTools.dirs,
                    location: target.location
                )
                guard !closed, castLocation == target.location else {
                    await session.stopCast(token: token)
                    return
                }
                castToken = token
                if position.isFinite, position > 5 {
                    try? await session.castSeek(token: token, seconds: position)
                }
                showCastPanel(name: target.name)
            } catch {
                guard !closed, castLocation == target.location else { return }
                castLocation = nil
                playerView.isHidden = false
                show(error: errorDetail(error))
            }
        }
    }

    @objc private func stopCastChosen() {
        let position = castPosition
        endCast()
        playerView.isHidden = false
        if position > 0 {
            player.seek(to: CMTime(seconds: position, preferredTimescale: 600))
        }
    }

    private func showCastPanel(name: String) {
        spinner.stopAnimation(nil)
        spinner.isHidden = true
        castName.stringValue = name
        castPanel.isHidden = false
        guard let token = castToken else { return }
        let session = session
        castPollTask = Task { [weak self] in
            while !Task.isCancelled {
                if let status = try? await session.castStatus(token: token) {
                    self?.update(cast: status)
                }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }

    private func update(cast status: CastStatus) {
        guard castToken != nil else { return }
        var duration = status.duration
        if duration <= 0, let item = player.currentItem, item.duration.isNumeric {
            duration = item.duration.seconds
        }
        castPosition = status.position
        castSlider.maxValue = max(duration, 1)
        castSlider.isEnabled = duration > 0
        // Don't fight the user's drag.
        if NSEvent.pressedMouseButtons == 0 {
            castSlider.doubleValue = status.position
        }
        castTime.stringValue = "\(Self.clock(status.position)) / \(Self.clock(duration))"
        let playing: Bool
        if case .paused = status.state { playing = false } else if case .stopped = status.state { playing = false } else { playing = true }
        castPlayPause.tag = playing ? 1 : 0
        castPlayPause.image = NSImage(
            systemSymbolName: playing ? "pause.fill" : "play.fill",
            accessibilityDescription: playing ? "Pause" : "Play"
        )
    }

    @objc private func toggleCastPlayback() {
        guard let token = castToken else { return }
        let (session, playing) = (session, castPlayPause.tag == 1)
        Task {
            do {
                if playing { try await session.castPause(token: token) } else { try await session.castPlay(token: token) }
            } catch {
                show(error: errorDetail(error))
            }
        }
    }

    @objc private func castSliderMoved() {
        guard let token = castToken else { return }
        let (session, seconds) = (session, castSlider.doubleValue)
        Task { try? await session.castSeek(token: token, seconds: seconds) }
    }

    /// Stop the renderer, if one is playing, and forget it.
    private func endCast() {
        castPollTask?.cancel()
        castPollTask = nil
        castPanel.isHidden = true
        castLocation = nil
        guard let token = castToken else { return }
        castToken = nil
        let session = session
        Task { await session.stopCast(token: token) }
    }

    private static func clock(_ seconds: Double) -> String {
        let total = Int(seconds.isFinite ? max(seconds, 0) : 0)
        return String(format: "%d:%02d:%02d", total / 3600, total / 60 % 60, total % 60)
    }

    /// Match the window's shape to the video the first time its size is known.
    private func fitWindowToVideo() {
        guard let size = player.currentItem?.presentationSize, size.width > 0, size.height > 0,
              window.contentAspectRatio != size, !window.styleMask.contains(.fullScreen) else { return }
        window.contentAspectRatio = size
        let width = window.contentLayoutRect.width
        window.setContentSize(NSSize(width: width, height: (width * size.height / size.width).rounded()))
    }
}
