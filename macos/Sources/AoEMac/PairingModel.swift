import Foundation
import AoEMacCore

/// The iPhone pairing screen's state.
enum PairingPhase: Equatable {
    case idle
    case loading
    case showing(PairCode)
    case claimed(PairCode, number: Int, device: String, ip: String)
    case allowed(PairCode)
    case signedIn
    case ended(String)
    case failed(String)

    var codeID: String? {
        switch self {
        case .showing(let code), .claimed(let code, _, _, _), .allowed(let code):
            return code.id
        default:
            return nil
        }
    }
}
