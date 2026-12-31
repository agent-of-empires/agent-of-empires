import Foundation
import AoEMacCore

/// The iPhone pairing screen's state.
enum PairingPhase: Equatable {
    case idle
    case loading
    case showing(PairCode)
    case claimed(PairCode, number: Int, device: String, ip: String)
    case deciding(PairCode)
    case allowed(PairCode)
    case signedIn
    case closing(PairCode, message: String)
    case ended(String)
    case failed(String)

    var codeID: String? {
        switch self {
        case .showing(let code), .claimed(let code, _, _, _), .deciding(let code),
             .allowed(let code), .closing(let code, _):
            return code.id
        default:
            return nil
        }
    }
}
