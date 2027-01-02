import Foundation
import AoEMacCore

/// The iPhone pairing screen's state.
public enum PairingPhase: Equatable {
    case idle
    case loading
    case showing(PairCode)
    case claimed(PairCode, number: Int, device: String, ip: String)
    case deciding(PairCode)
    case allowed(PairCode)
    case checking(PairCode)
    case unavailable(PairCode, String)
    case signedIn
    case closing(PairCode, message: String)
    case unconfirmed(PairCode, String)
    case ended(String)
    case failed(String)

    public var codeID: String? {
        switch self {
        case .showing(let code), .claimed(let code, _, _, _), .deciding(let code),
             .allowed(let code), .checking(let code), .closing(let code, _),
             .unconfirmed(let code, _), .unavailable(let code, _):
            return code.id
        default:
            return nil
        }
    }
}
