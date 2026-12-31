@preconcurrency import AVFoundation
import ExpoModulesCore
import OSLog
import Vision

/// The picture of one of the Mac's cameras, and the QR codes in it. An app on a Mac also sees an iPhone nearby, so people
/// choose by name. Nothing of the picture is kept or sent.
final class MacCameraView: ExpoView {
  let onCameras = EventDispatcher()
  let onScanned = EventDispatcher()
  let onFailed = EventDispatcher()

  /// The `uniqueID` of the camera to show. Without one, or with one that is gone, the first of the list.
  var camera: String? {
    didSet { if window != nil { look() } }
  }

  private let feed = CameraFeed()
  private lazy var picture = AVCaptureVideoPreviewLayer(session: feed.session)
  private var found: AVCaptureDevice.DiscoverySession?
  private var changes: NSKeyValueObservation?
  private var shown: AVCaptureDevice?
  /// An `AVCaptureDevice.RotationCoordinator` for the camera that is shown, from iOS 17.
  private var level: AnyObject?
  private var levels: NSKeyValueObservation?

  required init(appContext: AppContext? = nil) {
    super.init(appContext: appContext)
    clipsToBounds = true
    picture.videoGravity = .resizeAspectFill
    layer.addSublayer(picture)
    feed.onStarted = { [weak self] in self?.turn() }
    feed.onCode = { [weak self] code in if self?.window != nil { self?.onScanned(["data": code]) } }
    feed.onFailed = { [weak self] error in
      guard let self, shown != nil else { return }
      Logger(subsystem: "aoe", category: "camera").error("\(String(describing: error))")
      onFailed()
    }
  }

  override func layoutSubviews() {
    super.layoutSubviews()
    CATransaction.begin()
    CATransaction.setDisableActions(true)
    picture.frame = bounds
    CATransaction.commit()
  }

  override func didMoveToWindow() {
    super.didMoveToWindow()
    if window == nil {
      changes = nil
      found = nil
      shown = nil
      level = nil
      levels = nil
      // Also turns the camera's light off.
      feed.show(nil)
    } else if found == nil {
      let found = AVCaptureDevice.DiscoverySession(
        deviceTypes: MacCameras.kinds, mediaType: .video, position: .unspecified)
      self.found = found
      changes = found.observe(\.devices) { [weak self] _, _ in DispatchQueue.main.async { self?.look() } }
      look()
    }
  }

  /// What is there now, and which of them is shown.
  private func look() {
    guard let found else { return }
    let cameras = MacCameras.inOrder(found.devices)
    let next = cameras.first { $0.uniqueID == camera } ?? cameras.first
    if next?.uniqueID != shown?.uniqueID {
      shown = next
      feed.show(next)
    }
    let names = cameras.map { ["id": $0.uniqueID, "name": $0.localizedName] }
    onCameras(["cameras": names, "current": next?.uniqueID ?? NSNull()])
  }

  /// Upright, and as in a mirror, which is easier to hold a phone up to. The frames that are read stay as they are.
  private func turn() {
    guard let shows = picture.connection else { return }
    if #available(iOS 17, *), let shown {
      // Each camera has its own angle: a Mac hands an iPad app its picture on its side, as an iPhone's sensor does.
      if (level as? AVCaptureDevice.RotationCoordinator)?.device !== shown {
        let now = AVCaptureDevice.RotationCoordinator(device: shown, previewLayer: picture)
        level = now
        levels = now.observe(\.videoRotationAngleForHorizonLevelPreview) { [weak self] _, _ in
          DispatchQueue.main.async { self?.turn() }
        }
      }
      if let angle = (level as? AVCaptureDevice.RotationCoordinator)?.videoRotationAngleForHorizonLevelPreview,
        shows.isVideoRotationAngleSupported(angle)
      { shows.videoRotationAngle = angle }
    }
    guard shows.isVideoMirroringSupported else { return }
    shows.automaticallyAdjustsVideoMirroring = false
    shows.isVideoMirrored = true
  }
}

/// Runs a camera beside the main thread, which starting it would hold up. The callbacks come on the main thread.
private final class CameraFeed: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
  let session = AVCaptureSession()
  @MainActor var onStarted: () -> Void = {}
  @MainActor var onCode: (String) -> Void = { _ in }
  @MainActor var onFailed: (Error?) -> Void = { _ in }

  /// The newest `show`. An older one fails for a camera that is no longer shown.
  @MainActor private var asked = 0
  private let frames = AVCaptureVideoDataOutput()
  private let queue = DispatchQueue(label: "aoe.mac-camera", qos: .userInitiated)
  /// Only on `queue`.
  private var nextRead = Date.distantPast
  /// Only on `queue`: the `show` that came last there.
  private var running = 0

  override init() {
    super.init()
    frames.alwaysDiscardsLateVideoFrames = true
    frames.setSampleBufferDelegate(self, queue: queue)
    NotificationCenter.default.addObserver(
      self, selector: #selector(broke), name: AVCaptureSession.runtimeErrorNotification, object: session)
  }

  @MainActor func show(_ device: AVCaptureDevice?) {
    asked += 1
    let mine = asked
    queue.async { [self] in
      running = mine
      do {
        try use(device)
        device == nil ? session.stopRunning() : session.startRunning()
        DispatchQueue.main.async { self.onStarted() }
      } catch {
        fail(mine, error)
      }
    }
  }

  private func fail(_ which: Int, _ error: Error?) {
    DispatchQueue.main.async { if which == self.asked { self.onFailed(error) } }
  }

  private func use(_ device: AVCaptureDevice?) throws {
    session.beginConfiguration()
    defer { session.commitConfiguration() }
    session.inputs.forEach(session.removeInput)
    guard let device else { return }
    let input = try AVCaptureDeviceInput(device: device)
    guard session.canAddInput(input) else { throw CocoaError(.featureUnsupported) }
    session.addInput(input)
    if session.outputs.isEmpty, session.canAddOutput(frames) { session.addOutput(frames) }
  }

  @objc private func broke(_ note: Notification) {
    let error = note.userInfo?[AVCaptureSessionErrorKey] as? Error
    // Once another camera runs, the error was the one's before it.
    queue.async { [self] in if !session.isRunning { fail(running, error) } }
  }

  func captureOutput(_: AVCaptureOutput, didOutput frame: CMSampleBuffer, from _: AVCaptureConnection) {
    guard nextRead <= Date(), let image = CMSampleBufferGetImageBuffer(frame) else { return }
    nextRead = Date() + 0.15
    guard let code = MacCameras.code(in: VNImageRequestHandler(cvPixelBuffer: image)) else { return }
    DispatchQueue.main.async { self.onCode(code) }
  }
}

enum MacCameras {
  static var kinds: [AVCaptureDevice.DeviceType] {
    if #available(iOS 17, *) { return [.builtInWideAngleCamera, .external, .continuityCamera] }
    return [.builtInWideAngleCamera]
  }

  /// The Mac's own first, an iPhone last. For the kinds, app.json has to ask macOS to name them
  /// (`NSCameraUseExternalDeviceType`): else each of them calls itself built in.
  static func inOrder(_ cameras: [AVCaptureDevice]) -> [AVCaptureDevice] {
    let own = { (camera: AVCaptureDevice) in camera.deviceType == .builtInWideAngleCamera && !camera.isContinuityCamera }
    let place = { (camera: AVCaptureDevice) in camera.isContinuityCamera ? 2 : own(camera) ? 0 : 1 }
    // Before iOS 17 an external camera calls itself built in as well, so two equal ones share a name.
    let ownIsSure = if #available(iOS 17, *) { true } else { false }
    let one = onceEach(
      cameras.map { Entry(name: $0.localizedName, own: own($0), side: $0.position) }, ownIsSure: ownIsSure)
    return one.map { cameras[$0] }.enumerated()
      .sorted { (place($0.element), $0.offset) < (place($1.element), $1.offset) }.map(\.element)
  }

  struct Entry {
    let name: String
    let own: Bool
    let side: AVCaptureDevice.Position
  }

  /// Which of them to list. A Mac offers an iPad app its own camera twice, as the one in front and the one at the back.
  /// The two have different ids. Unless `ownIsSure`, only such a pair counts as one camera.
  static func onceEach(_ all: [Entry], ownIsSure: Bool) -> [Int] {
    all.indices.filter { i in
      guard all[i].own else { return true }
      let twins = all.indices.filter { all[$0].own && all[$0].name == all[i].name }
      let front = twins.first { all[$0].side == .front }
      guard ownIsSure else { return all[i].side != .back || front == nil }
      return i == front ?? twins[0]
    }
  }

  static func code(in picture: VNImageRequestHandler) -> String? {
    let request = VNDetectBarcodesRequest()
    request.symbologies = [.qr]
    try? picture.perform([request])
    return request.results?.lazy.compactMap(\.payloadStringValue).first
  }
}
