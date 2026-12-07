import Foundation
import RustStreamFFI

struct ProviderInfo: Codable, Identifiable, Hashable {
    var id: String { name }
    let name: String
    let mainUrl: String
    let lang: String
    let hasMainPage: Bool
}

struct SearchItem: Codable, Identifiable, Hashable {
    var id: String { "\(apiName)|\(url)" }
    let name: String
    let url: String
    let apiName: String
    let posterUrl: String?
    let year: Int?
}

struct HomePageList: Codable, Identifiable {
    var id: String { name }
    let name: String
    let list: [SearchItem]
}

struct HomePageResponse: Codable {
    let items: [HomePageList]
    let hasNext: Bool
}

struct EpisodeItem: Codable, Identifiable, Hashable {
    var id: String { data }
    let data: String
    let name: String?
    let season: Int?
    let episode: Int?
    let posterUrl: String?
    let description: String?
}

struct LoadDetail: Codable {
    let name: String
    let url: String
    let apiName: String
    let posterUrl: String?
    let plot: String?
    let year: Int?
    let episodes: [EpisodeItem]
    let streamUrl: String?
}

struct ExtractorLink: Codable, Identifiable {
    var id: String { url }
    let source: String
    let name: String
    let url: String
    let referer: String
    let quality: Int
    let isM3u8: Bool
}

struct PluginEntry: Codable, Identifiable {
    var id: String { internalName }
    let name: String
    let internalName: String
    let version: Int
    let url: String
    let sha256: String?
    let description: String?
}

struct AppState: Codable {
    var providers: [ProviderInfo] = []
    var activeProvider: String? = nil
    var home: HomePageResponse? = nil
    var searchResults: [SearchItem] = []
    var detail: LoadDetail? = nil
    var links: [ExtractorLink] = []
    var repos: [String] = []
    var availablePlugins: [PluginEntry] = []
    var installedPlugins: [String] = []
    var loading: Bool = false
    var error: String? = nil
}

private struct FfiResponse: Codable {
    let ok: AppState?
    let error: String?
}

@MainActor
final class RustStreamStore: ObservableObject {
    @Published var state = AppState()
    @Published var isBusy = false
    @Published var lastError: String? = nil

    private let handle: OpaquePointer?
    private let queue = DispatchQueue(label: "com.ruststream.ffi", qos: .userInitiated)

    init() {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first!
        let dataDir = docs.appendingPathComponent("ruststream", isDirectory: true).path
        self.handle = dataDir.withCString { ruststream_app_new($0) }
        if let h = self.handle, let ptr = ruststream_app_state(h) {
            let raw = String(cString: ptr)
            ruststream_string_free(ptr)
            applyResponse(raw)
        } else {
            self.lastError = "Failed to initialize RustStream core."
        }
    }

    deinit {
        if let h = handle {
            ruststream_app_free(h)
        }
    }

    func dispatch(_ payload: [String: Any]) {
        guard let h = handle,
              let data = try? JSONSerialization.data(withJSONObject: payload),
              let json = String(data: data, encoding: .utf8) else {
            lastError = "Invalid event payload"
            return
        }
        isBusy = true
        lastError = nil
        queue.async { [weak self] in
            let result = json.withCString { cStr -> String? in
                guard let ptr = ruststream_app_dispatch(h, cStr) else { return nil }
                let s = String(cString: ptr)
                ruststream_string_free(ptr)
                return s
            }
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.isBusy = false
                if let raw = result {
                    self.applyResponse(raw)
                } else {
                    self.lastError = "Empty response from RustStream core"
                }
            }
        }
    }

    private func applyResponse(_ raw: String) {
        guard let data = raw.data(using: .utf8),
              let decoded = try? JSONDecoder().decode(FfiResponse.self, from: data) else {
            lastError = "Failed to decode core response"
            return
        }
        if let ok = decoded.ok {
            self.state = ok
            self.lastError = ok.error
        } else if let err = decoded.error {
            self.lastError = err
        }
    }
}
