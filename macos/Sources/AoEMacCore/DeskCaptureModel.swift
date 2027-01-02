import Foundation

@MainActor
public final class DeskCaptureModel: ObservableObject {
    @Published public var desks: [Desk]
    @Published public var selectedDeskID: String
    @Published public var text = ""
    @Published public private(set) var busy = false
    @Published public private(set) var confirmation: String?
    @Published public private(set) var errorMessage: String?

    private let client: DeskCaptureClient?

    public init(desks: [Desk], selectedDeskID: String? = nil, client: DeskCaptureClient?) {
        self.desks = desks
        self.selectedDeskID = desks.first(where: { $0.id == selectedDeskID })?.id
            ?? desks.first?.id ?? ""
        self.client = client
    }

    public func add() {
        guard !busy else { return }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            errorMessage = DeskCaptureError.emptyText.errorDescription
            confirmation = nil
            return
        }
        guard let client else {
            errorMessage = "Could not find the aoe program. Reinstall Agent of Empires."
            confirmation = nil
            return
        }
        let deskID = selectedDeskID
        let title = desks.first(where: { $0.id == deskID })?.title ?? deskID
        busy = true
        confirmation = nil
        errorMessage = nil
        Task { @MainActor [weak self] in
            let result: Error? = await Task.detached(priority: .userInitiated) { () -> Error? in
                do {
                    try client.add(deskID: deskID, text: trimmed)
                    return nil
                } catch {
                    return error
                }
            }.value
            guard let self else { return }
            self.busy = false
            if let result {
                self.errorMessage = result.localizedDescription
            } else {
                self.text = ""
                self.confirmation = "Added to \(title)."
            }
        }
    }
}
