import Foundation
import ServiceManagement

/// Whether the Mac app opens when the user logs in.
public enum LoginItemState: String, Equatable, Sendable {
    case notRegistered
    case enabled
    case requiresApproval
    case notFound
    case unknown
}

public protocol LoginItemControlling {
    var state: LoginItemState { get }
    func register() throws
    func unregister() throws
}

/// The login item macOS registers for the app (`SMAppService.mainApp`).
public struct SystemLoginItem: LoginItemControlling {
    public init() {}

    public var state: LoginItemState {
        LoginItemMapping.map(SMAppService.mainApp.status)
    }

    public func register() throws {
        try SMAppService.mainApp.register()
    }

    public func unregister() throws {
        try SMAppService.mainApp.unregister()
    }
}

public enum LoginItemMapping {
    public static func map(_ status: SMAppService.Status) -> LoginItemState {
        switch status {
        case .notRegistered:
            return .notRegistered
        case .enabled:
            return .enabled
        case .requiresApproval:
            return .requiresApproval
        case .notFound:
            return .notFound
        @unknown default:
            return .unknown
        }
    }
}
