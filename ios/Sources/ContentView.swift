import AVKit
import SwiftUI

struct ContentView: View {
    @StateObject private var store = RustStreamStore()

    var body: some View {
        TabView {
            BrowseView(store: store)
                .tabItem { Label("Browse", systemImage: "film") }
            PluginsView(store: store)
                .tabItem { Label("Plugins", systemImage: "puzzlepiece.extension") }
        }
        .overlay(alignment: .top) {
            if let err = store.lastError, !err.isEmpty {
                Text(err)
                    .font(.caption)
                    .padding(8)
                    .background(.red.opacity(0.9))
                    .foregroundStyle(.white)
                    .cornerRadius(8)
                    .padding(.top, 8)
                    .onTapGesture { store.lastError = nil }
            }
        }
    }
}

struct BrowseView: View {
    @ObservedObject var store: RustStreamStore
    @State private var query = ""
    @State private var selectedProvider = ""
    @State private var selectedItem: SearchItem? = nil

    var body: some View {
        NavigationStack {
            List {
                if !store.state.providers.isEmpty {
                    Picker("Provider", selection: $selectedProvider) {
                        ForEach(store.state.providers) { p in
                            Text(p.name).tag(p.name)
                        }
                    }
                    .onChange(of: selectedProvider) { newVal in
                        guard !newVal.isEmpty else { return }
                        store.dispatch(["type": "loadHome", "provider": newVal, "page": 1])
                    }
                } else {
                    Text("No providers loaded. Add a repo in the Plugins tab.")
                        .foregroundStyle(.secondary)
                }

                if !store.state.searchResults.isEmpty {
                    Section("Search Results") {
                        ForEach(store.state.searchResults) { item in
                            ItemRow(item: item) { openDetail(item) }
                        }
                    }
                } else if let home = store.state.home {
                    ForEach(home.items) { row in
                        Section(row.name) {
                            ForEach(row.list) { item in
                                ItemRow(item: item) { openDetail(item) }
                            }
                        }
                    }
                }
            }
            .navigationTitle("RustStream")
            .searchable(text: $query, prompt: "Search media")
            .onSubmit(of: .search) {
                let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !q.isEmpty else { return }
                store.dispatch(["type": "search", "query": q, "page": 1])
            }
            .onAppear {
                if selectedProvider.isEmpty, let first = store.state.activeProvider ?? store.state.providers.first?.name {
                    selectedProvider = first
                    store.dispatch(["type": "loadHome", "provider": first, "page": 1])
                }
            }
            .navigationDestination(item: $selectedItem) { item in
                DetailView(store: store, item: item)
            }
        }
    }

    private func openDetail(_ item: SearchItem) {
        selectedItem = item
        store.dispatch(["type": "loadDetail", "provider": item.apiName, "url": item.url])
    }
}

struct ItemRow: View {
    let item: SearchItem
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 12) {
                AsyncImage(url: item.posterUrl.flatMap(URL.init)) { img in
                    img.resizable().scaledToFill()
                } placeholder: {
                    Color.gray.opacity(0.2)
                }
                .frame(width: 48, height: 68)
                .cornerRadius(6)
                .clipped()

                VStack(alignment: .leading, spacing: 4) {
                    Text(item.name).font(.headline).lineLimit(2)
                    Text(item.apiName).font(.caption).foregroundStyle(.secondary)
                }
            }
        }
    }
}

struct DetailView: View {
    @ObservedObject var store: RustStreamStore
    let item: SearchItem
    @State private var activePlayer: AVPlayer? = nil

    var body: some View {
        List {
            if let detail = store.state.detail {
                Section {
                    if let plot = detail.plot, !plot.isEmpty {
                        Text(plot).font(.body)
                    }
                    if let direct = detail.streamUrl, !direct.isEmpty {
                        Button("Play Stream") {
                            playURL(direct)
                        }
                        .buttonStyle(.borderedProminent)
                    }
                }

                if !detail.episodes.isEmpty {
                    Section("Episodes") {
                        ForEach(detail.episodes) { ep in
                            Button {
                                store.dispatch([
                                    "type": "playEpisode",
                                    "provider": detail.apiName,
                                    "data": ep.data,
                                ])
                            } label: {
                                let label = ep.name ?? "Episode \(ep.episode ?? 1)"
                                Text(label)
                            }
                        }
                    }
                }

                if !store.state.links.isEmpty {
                    Section("Links") {
                        ForEach(store.state.links) { link in
                            Button("\(link.name) (\(link.quality)p)") {
                                playURL(link.url)
                            }
                        }
                    }
                }
            } else {
                ProgressView("Loading...")
            }
        }
        .navigationTitle(item.name)
        .onChange(of: store.state.links.first?.url) { newUrl in
            if let u = newUrl, activePlayer == nil {
                playURL(u)
            }
        }
        .fullScreenCover(item: Binding(
            get: { activePlayer.map { PlayerBox(player: $0) } },
            set: { if $0 == nil { activePlayer?.pause(); activePlayer = nil } }
        )) { box in
            VideoPlayer(player: box.player)
                .ignoresSafeArea()
                .onAppear { box.player.play() }
        }
    }

    private func playURL(_ raw: String) {
        guard let url = URL(string: raw) else { return }
        activePlayer = AVPlayer(url: url)
    }
}

private struct PlayerBox: Identifiable {
    let id = UUID()
    let player: AVPlayer
}

struct PluginsView: View {
    @ObservedObject var store: RustStreamStore
    @State private var repoUrl = ""

    var body: some View {
        NavigationStack {
            List {
                Section("Add Repository") {
                    TextField("https://.../repo.json", text: $repoUrl)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button("Add Repo") {
                        let u = repoUrl.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !u.isEmpty else { return }
                        store.dispatch(["type": "addRepo", "url": u])
                        repoUrl = ""
                    }
                }

                Section("Installed (\(store.state.installedPlugins.count))") {
                    ForEach(store.state.installedPlugins, id: \.self) { name in
                        HStack {
                            Text(name)
                            Spacer()
                            Button("Remove", role: .destructive) {
                                store.dispatch(["type": "uninstallPlugin", "internalName": name])
                            }
                        }
                    }
                }

                Section("Available (\(store.state.availablePlugins.count))") {
                    ForEach(store.state.availablePlugins) { plugin in
                        HStack {
                            VStack(alignment: .leading) {
                                Text(plugin.name).font(.headline)
                                if let desc = plugin.description {
                                    Text(desc).font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            Spacer()
                            Button("Install") {
                                var payload: [String: Any] = [
                                    "type": "installPlugin",
                                    "internalName": plugin.internalName,
                                    "url": plugin.url,
                                ]
                                if let sha = plugin.sha256 {
                                    payload["sha256"] = sha
                                }
                                store.dispatch(payload)
                            }
                            .buttonStyle(.bordered)
                        }
                    }
                }
            }
            .navigationTitle("Plugins")
        }
    }
}
