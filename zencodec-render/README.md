# zencodec-render

Render a decoded [`zencodec`](https://crates.io/crates/zencodec) image onto an oriented canvas in your target pixel format and color space. Keeps color management and canvas projection in an optional companion crate outside core codecs.

## Quick start

```toml
[dependencies]
zencodec-render = "0.1"
```

```rust,ignore
use zencodec_render::Renderer;

let renderer = Renderer::new(storage).with_cms(&cms);
let image = renderer.render_first(&mut images)?; // None only for an empty collection
```

## Features

- Default (`no_std + alloc`, `#![forbid(unsafe_code)]`): oriented canvas projection, color conversion, and auxiliary plane alignment for still images and collections.
- `media`: adds `VideoRenderPlan` and `VideoCapturePlan` adapters for [`zencodec-media`](https://crates.io/crates/zencodec-media) frames.

## Behavior and contracts

The default target is full-canvas sRGB RGBA8, with depth rounding and display-range clipping (alpha remains present). Use `with_request(RenderRequest::new(descriptor))` for the current sample color space, then configure the target, region, and conversion options explicitly. Regions use oriented canvas coordinates.

Unknown composition/orientation, unavailable samples, unqualified auxiliary alignment, and unsupported color conversion fail explicitly. A supplied CMS may be required; omitting it does not authorize relabeling pixels.

- `render_first` renders the first top-level image in discovery order without skipping unsupported images or selecting a thumbnail; each call starts discovery again. Use a cursor with `render_selected` for traversal.
- `render_selected` uses the collection's cancellation and policy, publishing the final image once.
- `render` accepts an already-decoded `ImageOutput`.

The managed storage pool charges output owners, including retained auxiliary planes; it does not bound native codec or CMS workspace. Rendering currently reconstructs the full selection and copies geometry even for identity. Resizing and HDR display mapping remain unqualified.

`render`, `render_with_preset`, and `geometry::project` accept `Option<&dyn Pulse>`. `None` adds no per-call control; policy and storage requirements still apply. Selected rendering continues to use the collection's retained control.

See the [render contract](https://github.com/imazen/zencodec/blob/main/docs/render-contract.md) and [native tests](https://github.com/imazen/zencodec/blob/main/perf/spatial-validation/src/canvas_render_tests.rs).

## License

Licensed under either of [Apache-2.0](https://github.com/imazen/zencodec/blob/main/LICENSE-APACHE) or [MIT](https://github.com/imazen/zencodec/blob/main/LICENSE-MIT) at your option.
