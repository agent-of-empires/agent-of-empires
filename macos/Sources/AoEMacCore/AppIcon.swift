import AppKit

/// The bundled app icon for one system appearance.
public enum AppIconVariant: String, CaseIterable, Sendable {
    case light = "AppIcon"
    case dark = "AppIcon-dark"

    public init(darkAppearance: Bool) {
        self = darkAppearance ? .dark : .light
    }
}

/// Picks the light or dark app icon and installs it as the running app's icon.
public enum AppIcon {
    public static func variant(for appearance: NSAppearance) -> AppIconVariant {
        let isDark = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
        return AppIconVariant(darkAppearance: isDark)
    }

    public static func image(for variant: AppIconVariant, in bundle: Bundle = .main) -> NSImage? {
        guard let url = bundle.url(forResource: variant.rawValue, withExtension: "icns") else {
            return nil
        }
        return NSImage(contentsOf: url)
    }

    @MainActor
    public static func apply(
        for appearance: NSAppearance,
        in bundle: Bundle = .main,
        to application: NSApplication? = nil
    ) {
        guard let image = image(for: variant(for: appearance), in: bundle) else { return }
        (application ?? NSApplication.shared).applicationIconImage = image
    }
}
