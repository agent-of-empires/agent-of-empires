import SwiftUI

public struct QuickCaptureView: View {
    @ObservedObject private var model: DeskCaptureModel
    private let onClose: () -> Void
    @FocusState private var textFocused: Bool

    public init(model: DeskCaptureModel, onClose: @escaping () -> Void) {
        self.model = model
        self.onClose = onClose
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("Desk", selection: $model.selectedDeskID) {
                ForEach(model.desks) { desk in
                    Text(desk.title).tag(desk.id)
                }
            }
            .pickerStyle(.menu)
            .disabled(model.busy)
            TextField("What do you want to add?", text: $model.text, axis: .vertical)
                .lineLimit(3...6)
                .textFieldStyle(.roundedBorder)
                .focused($textFocused)
                .disabled(model.busy)
                .accessibilityIdentifier("quick-capture-text")
            if let confirmation = model.confirmation {
                Text(confirmation)
                    .font(.callout)
                    .foregroundStyle(.green)
            }
            if let error = model.errorMessage {
                Text(error)
                    .font(.callout)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }
            HStack {
                if model.busy {
                    ProgressView()
                        .controlSize(.small)
                }
                Spacer()
                Button("Cancel", action: onClose)
                    .keyboardShortcut(.cancelAction)
                Button("Add") { model.add() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(
                        model.busy
                            || model.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    )
                    .accessibilityIdentifier("quick-capture-add")
            }
        }
        .padding(20)
        .frame(width: 420, alignment: .leading)
        .onAppear {
            DispatchQueue.main.async { textFocused = true }
        }
    }
}
