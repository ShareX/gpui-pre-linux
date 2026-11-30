# ShareX copy of gpui-pre-linux

`gpui-pre-linux` 0.3.15, Zed's `gpui_linux` crate as published on crates.io, under the Apache License 2.0
(`LICENSE-APACHE`). The first commit is the published package, unchanged. The branch `sharex` adds the patches below.

| Patch | What and why | Upstream |
|---|---|---|
| Stay on the first Wayland seat (`src/linux/wayland/client.rs`, lines marked `ShareX patch: zed#66735`) | With more than one `wl_seat`, the client moved its pointer and keyboard to the last seat offered, so its windows ignored the user's keyboard and mouse. It now binds the first seat the registry lists and ignores the others, at startup and later. Not handled: if that first seat is removed while the app runs, it does not move to another one until the app restarts | Zed issue 66735, no fix released on 1 December 2026 |

Drop this copy once a `gpui-pre-linux` release fixes the issue.
