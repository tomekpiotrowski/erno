---
title: Serving the web app
description: Serve the browser application from the same origin as the API
sidebar:
  order: 17
---

> **Source**: `api/src/web_app.rs`

By default an Erno API and its browser application are separate deployments on separate origins. For a small deployment — one binary on one machine — the API can hand out the browser application itself. There is then no second web server and no cross-origin set-up.

```rust
use erno::web_app::DirectoryAssets;

BootConfig::new(app_info, router, job_registry(), job_schedule())
    .with_web_app(DirectoryAssets::new("../app/dist/app/browser"))
```

Every request that matches no route is then answered from those files:

| Request | Answer |
|---------|--------|
| `GET /` | `index.html` |
| `GET /main.js` (a file that exists) | the file, with its content type |
| `GET /missing.js` (has an extension, no such file) | `404` |
| `GET /rooms/kitchen` (no extension) | `index.html`, so links into the application's own routes work |
| anything under `/api`, `/admin/api`, `/ws`, `/dev` | `404` — never the page |
| methods other than `GET` and `HEAD` | `405` |

`index.html` is sent with `Cache-Control: no-cache`, so a new build is picked up on the next visit. Other files carry no caching header. These requests are not rate limited.

## Files compiled into the binary

`with_web_app` takes anything that implements `WebAssets`: one method that returns a file's contents by relative path. To ship a single binary, embed the built application, for example with [rust-embed](https://crates.io/crates/rust-embed):

```rust
use std::borrow::Cow;

use erno::web_app::WebAssets;
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../app/dist/app/browser"]
struct Browser;

impl WebAssets for Browser {
    fn get(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        <Browser as RustEmbed>::get(path).map(|file| file.data)
    }
}

BootConfig::new(app_info, router, job_registry(), job_schedule()).with_web_app(Browser)
```

`DirectoryAssets` reads from disk on every request and refuses paths that would leave its directory. It suits development and deployments that ship the built files beside the binary.

## Client configuration

Served this way, the browser application and the API share an origin: point `erno-angular` at relative addresses (`/api`, and `/ws` on the page's own host) and leave `[cors] allowed_origins` empty.
