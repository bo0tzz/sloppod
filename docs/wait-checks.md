# Wait checks

A session can wait on a **check** (`wait_for` with `check: {module, every, config?}`, [#72](https://github.com/bo0tzz/sloppod/issues/72)): a WebAssembly module of its own that the runtime runs every so often, without a model, until a run says to wake it.
It's for what sends no webhook: an upstream project's release, a package's version on a registry, an endpoint turning healthy.
This is how an agent builds one in its session's pod; [docs/api.md](api.md) ("Waits") has the rules the runtime holds it to, and [ADR 5](adr/0005-park-and-wake.md) why it's wasm.

## The contract

- The module exports a function `check`.
  Its input is the wait's `config`, as JSON; its output is JSON `{"wake": bool, "note"?: string}`.
- A run that says `wake` ends the wait and wakes the session with the note.
  One that fails (an error, a trap, a timeout, output that isn't that JSON) is kept with its error, and three failing in a row end the wait and wake the session with the last error.
- `wait_for` runs it once as it sets the wait and says how that went, so a broken module shows at once.
- Its HTTP is the PDK's own (below).
  Each request goes through the session's egress as the pod's own requests do, with the same credentials attached (GitHub's API with the session's token, say), and is refused where the pod's would be.
  On top of that: https only, to a public address, redirects answered rather than followed, 10 requests a run and 1 MiB an answer (unless the deployment sets otherwise).
- Nothing else: no files, environment, sockets, output or sleeping.
  A run gets about 10 seconds and 64 MiB.
- At most 5 MB of compiled wasm, WebAssembly 2.0 with tail calls and extended constants: no GC, threads, memory64 or exceptions.
  What `extism-js` and Rust's `wasm32-unknown-unknown` target produce fits.

## In JavaScript

```sh
mise use -g github:extism/js-pdk aqua:WebAssembly/binaryen
```

`check.js`:

```js
// Wakes the session once `repo` has a release other than `current`.
function check() {
  const { repo, current } = JSON.parse(Host.inputString());
  const r = Http.request({ url: `https://api.github.com/repos/${repo}/releases/latest`, method: "GET" });
  if (r.status !== 200) throw new Error(`GitHub answered ${r.status}: ${r.body}`);
  const tag = JSON.parse(r.body).tag_name;
  Host.outputString(JSON.stringify({ wake: tag !== current, note: tag === current ? `still ${tag}` : `${repo} released ${tag}` }));
}
module.exports = { check };
```

`check.d.ts`:

```ts
declare module "main" {
  export function check(): I32;
}
```

```sh
extism-js check.js -i check.d.ts -o check.wasm
```

Then `wait_for {reason: "a release of o/r after v1.2.0", check: {module: "check.wasm", every: "1h", config: {repo: "o/r", current: "v1.2.0"}}}`.

## In Rust

```sh
rustup target add wasm32-unknown-unknown
```

`Cargo.toml`: a `cdylib` with `extism-pdk`, `serde` (with `derive`) and `serde_json`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
extism-pdk = "1"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

`src/lib.rs`:

```rust
use extism_pdk::*;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Config { repo: String, current: String }

#[derive(Serialize)]
struct Said { wake: bool, note: String }

#[plugin_fn]
pub fn check(Json(config): Json<Config>) -> FnResult<Json<Said>> {
    let request = HttpRequest::new(format!("https://api.github.com/repos/{}/releases/latest", config.repo));
    let response = http::request::<()>(&request, None)?;
    if response.status_code() != 200 {
        return Err(Error::msg(format!("GitHub answered {}", response.status_code())).into());
    }
    let tag = response.json::<serde_json::Value>()?["tag_name"].as_str().unwrap_or_default().to_owned();
    Ok(Json(Said { wake: tag != config.current, note: tag }))
}
```

```sh
cargo build --release --target wasm32-unknown-unknown
# target/wasm32-unknown-unknown/release/<crate>.wasm
```
