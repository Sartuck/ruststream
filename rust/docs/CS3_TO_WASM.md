# Converting a CloudStream `.cs3` Plugin to RustStream `.wasm`

You cannot auto-compile a `.cs3` (Android DEX/Kotlin) directly into `.wasm`. Instead, port its `MainAPI` methods into a small Rust crate using `ruststream-sdk` (or a Tier-1 `.provider.json` if it only does static HTML CSS-selector scraping).

## 1. Inspect the `.cs3` Source

A `.cs3` file is a ZIP containing `classes.dex` and `manifest.json`. If you do not already have the Kotlin source repository, decompile `classes.dex` with `jadx` to read the `MainAPI` subclass (`name`, `mainUrl`, `lang`, `supportedTypes`, `getMainPage`, `search`, `load`, `loadLinks`).

> **Tip:** If the plugin only performs simple HTML GET requests and CSS-selector scraping with no custom crypto or request signing, you can skip Rust and write a Tier-1 `.provider.json` instead (see `rust/extensions/declarative/librivox.provider.json`).

## 2. Scaffold a WASM Crate

Ensure the WASM target is installed:

```sh
rustup target add wasm32-unknown-unknown
```

Scaffold a new provider crate:

```sh
cargo run --manifest-path rust/Cargo.toml -p ruststream-cli -- plugin new MyProvider
```

This creates `MyProvider/Cargo.toml` (`crate-type = ["cdylib"]`) and `MyProvider/src/lib.rs`.

> **Note:** `plugin new` writes `ruststream-sdk = { path = "../rust/crates/ruststream-sdk" }` in `Cargo.toml`. Adjust that relative path if you place `MyProvider` elsewhere.

## 3. Map CloudStream `MainAPI` to `ruststream_sdk::Provider`

| CloudStream (`MainAPI`) | RustStream (`ruststream_sdk::Provider`) |
|---|---|
| `name`, `mainUrl`, `lang`, `supportedTypes`, `hasMainPage` | `fn info(&self) -> ProviderInfo` |
| `getMainPage(page, request)` | `fn get_main_page(&self, page: u32, req: MainPageRequest) -> Result<HomePageResponse, String>` |
| `search(query)` | `fn search(&self, query: &str, page: u32) -> Result<Vec<SearchResponse>, String>` |
| `load(url)` | `fn load(&self, url: &str) -> Result<LoadResponse, String>` |
| `loadLinks(data, ...)` | `fn load_links(&self, data: &str) -> Result<Vec<ExtractorLink>, String>` |

Export the provider at the bottom of `src/lib.rs`:

```rust
export_provider!(MyProvider);
```

## 4. Replace Android/JVM Calls with `ruststream_sdk::host`

`wasm32-unknown-unknown` has no OS sockets or JVM libraries. Use the host functions exposed in `rust/crates/ruststream-sdk/src/lib.rs`:

| CloudStream / JVM | `ruststream_sdk::host` |
|---|---|
| `app.get(url)` | `host::http_get(url)` |
| `app.post(...)` / custom headers | `host::http_request(method, url, headers, body)` |
| `Jsoup` `.select(css)` / `.attr(...)` | `host::html_select(html, selector, attr)` |
| `parseJson` / JSONPath | `serde_json` or `host::json_path(json, path)` |
| `Base64` / `Mac` HmacSHA256 | `host::base64_encode`, `host::base64_decode`, `host::hmac_sha256` |
| Cloudflare / WebView bypass | Nothing to do: a challenged `http_get`/`http_request` is shown to the user and the call is run again. `host::solve_challenge(url)` (requires `allowChallengeSolver: true` in `plugins.json`) is only needed when the plugin wants the cookies itself |
| `Log.d` / `println` | `host::log(msg)` |

> **Note:** `ruststream-sdk` does not automatically unpack third-party CloudStream video embed extractors inside the guest. If a `.cs3` delegates to an external hoster not handled by `ruststream-extractors`, resolve that embed URL inside `load_links`.

## 5. Build, Test, and Package

```sh
# 1. Compile to .wasm
cargo build --manifest-path MyProvider/Cargo.toml --target wasm32-unknown-unknown --release

# 2. Test rs_info and live search locally
cargo run --manifest-path rust/Cargo.toml -p ruststream-cli -- plugin test MyProvider/target/wasm32-unknown-unknown/release/my_provider.wasm --query "test"

# 3. Generate a plugins.json entry with the required SHA-256 digest
cargo run --manifest-path rust/Cargo.toml -p ruststream-cli -- plugin pack MyProvider/target/wasm32-unknown-unknown/release/my_provider.wasm --name MyProvider --url https://example.com/MyProvider.wasm
```

- **Local testing:** Copy the compiled `.wasm` into `C:\Users\<User>\AppData\Roaming\com.ruststream.app\plugins\` (or your platform's `app_data_dir()/plugins`) and restart RustStream.
- **Distribution:** Host the `.wasm`, `plugins.json` (with `sha256` and `permissions.allowedDomains`), and `repo.json`, then add the `repo.json` URL in the app.
