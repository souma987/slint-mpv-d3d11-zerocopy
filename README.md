# Zero-Copy GPU Video Texture Interop: D3D11 ↔ D3D12

A Windows POC demonstrating a zero-copy GPU handoff from **libmpv's D3D11 renderer** to **Slint's wgpu/D3D12 renderer**. libmpv writes to a shareable D3D11 render target; DXGI exposes the same allocation to D3D12; wgpu imports it as a texture for Slint. Shared fences enforce ownership transfer in both directions without CPU-side waits.

## Core path

```text
libmpv (D3D11 render API)
        │ renders into
        ▼
ID3D11Texture2D ── DXGI shared NT handle ──► ID3D12Resource
                                                │
                                                ▼
                                      wgpu DX12 HAL texture
                                                │
                                                ▼
                                           Slint Image
```

D3D11 and D3D12 expose different interface objects for the **same shared allocation**. The texture is not copied when it crosses the API boundary: there is no CPU readback, staging buffer, or intermediate GPU texture copy between mpv's render target and the texture sampled by Slint. mpv still performs its normal GPU rendering into that target.

## How the APIs fit together

**Device matching.** Slint's `Window::set_rendering_notifier` exposes the active wgpu device and queue. The DX12 HAL provides the underlying `ID3D12Device`; its adapter LUID is used to create the D3D11 device on the same adapter. That D3D11 device is passed to `mpv_render_context_create` through `MPV_RENDER_PARAM_D3D11_INIT_PARAMS`, with the render API set to `d3d11`.

**Resource sharing and import.** Each ring-buffer slot is a shareable D3D11 texture created with `ID3D11Device::CreateTexture2D`. `IDXGIResource1::CreateSharedHandle` exports it; `ID3D12Device::OpenSharedHandle` opens it as an `ID3D12Resource`. The wgpu DX12 HAL wraps that resource with `texture_from_raw` and `create_texture_from_hal`; `Image::try_from` then exposes the wgpu texture to Slint. On each frame, libmpv receives the selected D3D11 texture through `MPV_RENDER_PARAM_D3D11_FBO` and renders directly into it.

**Cross-API synchronization.** Two shared fences provide explicit ownership transfer:

- `frame_fence` (D3D11 → D3D12): libmpv's render completes, D3D11 signals, and the D3D12 queue waits before Slint samples the new frame.
- `read_fence` (D3D12 → D3D11): the D3D12 queue signals after previously submitted Slint work; D3D11 waits for that value before reusing the old display slot.

Both waits are GPU-side queue/context operations; the CPU does not wait for frame completion. The release ordering assumes Slint's current winit path has submitted its rendering work before the UI-side signal is queued.

## Frame scheduling

A three-texture ring separates the **displayed**, **pending**, and **writable** slots. Only the newest pending frame is retained: a newer frame replaces an unconsumed one instead of building a queue of stale frames. The mpv update callback only wakes a dedicated render thread, which owns the `mpv_render_*` calls; completed frames are handed back to Slint through its UI event loop.

**Target:** Windows · libmpv v0.42.0 · D3D11 render API (`hwdec=auto`; D3D11VA observed) · D3D11/DXGI shared resources · D3D12 · wgpu DX12 HAL · Slint `wgpu_30`.
