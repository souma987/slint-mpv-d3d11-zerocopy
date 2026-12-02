// Slint (wgpu / DX12) + libmpv (D3D11 render API) のゼロコピー動画表示 POC
//
// FPS diagnostics:
// - update_cb: libmpv update callback count
// - mpv_frame: mpv_render_context_update() returned MPV_RENDER_UPDATE_FRAME
// - render: successful mpv_render_context_render() calls
// - overwrite: pending frame replaced before UI consumed it
// - ui_image: Slint Image property updates
// - before / after: Slint BeforeRendering / AfterRendering notifications
//
// 注意: AfterRendering はバックバッファの表示提出前であり、実際のモニター表示 FPS ではない。
//
// 使用する動画はFPS検証用動画で、肉眼でFPSが判別できます（フレームを交代させており、残像の安定性でわかる）
//
// libmpv vo=libmpv hwdec=auto
// FHD 144 fps 動画を ウィンドウサイズ720p で再生 -> 144fps表示
// FHD 144 fps 動画を ウィンドウサイズ QHD で再生 -> 120弱
// FHD 144 fps 動画を ウィンドウサイズ QHD、notify_resize(FHDハードコード) で再生 -> 144
// QHD 144 fps 動画を ウィンドウサイズ 720p で再生 -> 140程度
// QHD 144 fps 動画を ウィンドウサイズ QHD、 notify_resize(FHDハードコード) で再生 -> 120程度
// 144 でないときは、3D GPU 使用率100%張り付き
//
// 上記いずれの動画・ウィンドウサイズ条件でも、mpv.exe vo=gpu hwdec=auto なら144再生。このとき3D GPU は、FHDなら65%程度、QHD なら 85%程度。
//
// ログ：
// [FPS] update_cb= 119.0 | mpv_frame= 119.0 | render= 119.0 | overwrite=   0.0/s | ui_image= 119.0 | before= 119.0 | after= 119.0
// [AvgMax] A:(281919, 711500) B:(67353, 425800) C:(602498, 3803700) D:(32594, 103800) E:(7427027, 14637200) F:(8427270, 15607400)
// [FPS] update_cb= 119.9 | mpv_frame= 119.9 | render= 119.9 | overwrite=   0.0/s | ui_image= 119.9 | before= 119.9 | after= 119.9
// [AvgMax] A:(274437, 881300) B:(63927, 525200) C:(588191, 1263600) D:(32516, 77400) E:(7387840, 19437000) F:(8365315, 20819500)
//
// [FPS] update_cb= 117.9 | mpv_frame= 117.9 | render= 117.9 | overwrite=   0.0/s | ui_image= 117.9 | before= 117.9 | after= 117.9
// [AvgMax] A:(313951, 910600) B:(80450, 648100) C:(721607, 3446800) D:(38266, 139800) E:(7309049, 14287000) F:(8477036, 15358400)
// [TIMING] mpv_render_context_render = 0.641 ms, index = 0, read_release = 270, completed_before = 270(released), completed_after = 270
// [TIMING] mpv_render_context_render = 0.556 ms, index = 1, read_release = 271, completed_before = 271(released), completed_after = 271
//
// p.signal.notify_resize(1920, 1080); のとき：
// [FPS] update_cb= 143.9 | mpv_frame= 143.9 | render= 143.9 | overwrite=   0.0/s | ui_image= 143.9 | before= 143.9 | after= 143.9
// [AvgMax] A:(260244, 378500) B:(17210, 31500) C:(668646, 6967100) D:(31293, 70900) E:(5930084, 7014000) F:(6945731, 8098600)\
//
// なお、report swap はlibmpv の規約とは少しタイミングが違うが、libmpvのソースを見て問題ないことを確認済み。逆にこれがないと、240fps動画を再生すると120どころか60まで落ちる。

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libloading::{Library, Symbol};
use slint::wgpu_30::{WGPUConfiguration, WGPUSettings, wgpu};
use slint::{ComponentHandle, GraphicsAPI, Image, RenderingState, Weak};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
    ID3D12CommandQueue, ID3D12Device, ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1,
    IDXGIFactory4, IDXGIResource1,
};
use windows::core::{Interface, PCWSTR};

const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
const FPS_REPORT_INTERVAL: Duration = Duration::from_secs(1);

// リサイズは BeforeRendering だけで検出する（.slint 側に changed width/height は置かない）。
// - Slint の winit バックエンドは、最小化時のサイズ 0 の Resized を保持値にもレンダラにも渡さない
//   （Slint のソースで確認）。そのため window().size() が 0 を返すことはなく、サイズ 0 への対処は不要。
// - サイズが変われば Slint は再描画するので、BeforeRendering で必ず拾える。
//   DPI だけが変わった場合（論理サイズは不変）も、物理サイズの変化として拾える。
slint::slint! {
    #[edition = "1.19"]
    export component AppWindow inherits Window {
        title: "Slint + libmpv D3D11 Zero-Copy POC";
        preferred-width: 1280px;
        preferred-height: 720px;
        min-width: 320px;
        min-height: 180px;
        background: #000000;

        in property <image> video_frame;
        in property <string> hwdec_debug_text: "hwdec: initializing...";

        FocusScope {
            width: 100%;
            height: 100%;

            init => {
                self.focus();
            }

            key-pressed(event) => {
                if (event.text == "f" || event.text == "F") {
                    root.full-screen = !root.full-screen;
                    return accept;
                }
                reject
            }

            Image {
                source: root.video_frame;
                width: 100%;
                height: 100%;
                image-fit: contain;
            }

            Rectangle {
                x: 12px;
                y: 12px;
                width: debug-label.preferred-width + 16px;
                height: debug-label.preferred-height + 10px;
                background: #000000b0;
                border-radius: 4px;
                border-width: 1px;
                border-color: #ffffff30;

                debug-label := Text {
                    x: 8px;
                    y: 5px;
                    text: root.hwdec_debug_text;
                    color: #00ff88;
                    font-size: 13px;
                    font-family: "Consolas";
                }
            }
        }
    }
}

// --- FPS カウンター ---

#[derive(Default)]
struct FpsCounters {
    update_cb: AtomicU64,
    mpv_frame: AtomicU64,
    render: AtomicU64,
    overwrite: AtomicU64,
    ui_image: AtomicU64,
    before: AtomicU64,
    after: AtomicU64,
    a: Timer,
    b: Timer,
    c: Timer,
    d: Timer,
    e: Timer,
    f: Timer,
}

#[derive(Default)]
struct Timer {
    t0: AtomicU64,
    max: AtomicU64,
    sum: AtomicU64,
    count: AtomicU64,
}

impl Timer {
    fn set(&self) {
        self.t0.store(TIMER.get().unwrap().elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    fn report(&self) {
        let start = self.t0.load(Ordering::Relaxed);
        let end = TIMER.get().unwrap().elapsed().as_nanos() as u64;
        let nanos = end - start;
        self.max.fetch_max(nanos, Ordering::Relaxed);
        self.sum.fetch_add(nanos, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn agg(&self) -> (u64, u64) {
        let max = self.max.swap(0, Ordering::Relaxed);
        let sum = self.sum.swap(0, Ordering::Relaxed);
        let count = self.count.swap(0, Ordering::Relaxed);
        return (sum / count, max)
    }
}

#[derive(Default)]
struct FpsSample {
    update_cb: u64,
    mpv_frame: u64,
    render: u64,
    overwrite: u64,
    ui_image: u64,
    before: u64,
    after: u64,
}

impl FpsCounters {
    fn take(&self) -> FpsSample {
        FpsSample {
            update_cb: self.update_cb.swap(0, Ordering::Relaxed),
            mpv_frame: self.mpv_frame.swap(0, Ordering::Relaxed),
            render: self.render.swap(0, Ordering::Relaxed),
            overwrite: self.overwrite.swap(0, Ordering::Relaxed),
            ui_image: self.ui_image.swap(0, Ordering::Relaxed),
            before: self.before.swap(0, Ordering::Relaxed),
            after: self.after.swap(0, Ordering::Relaxed),
        }
    }
}

/// 1秒間隔で各段階の実測レートを標準出力へ表示する。
/// 実際の経過秒数で割るため、スレッドの起床が1秒からずれても概ね補正される。
fn spawn_fps_reporter(
    stats: Arc<FpsCounters>,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();

    let handle = std::thread::spawn(move || {
        let mut last = Instant::now();

        loop {
            std::thread::sleep(FPS_REPORT_INTERVAL);
            if stop_thread.load(Ordering::Acquire) {
                break;
            }

            let now = Instant::now();
            let elapsed = now.duration_since(last).as_secs_f64();
            last = now;
            if elapsed <= 0.0 {
                continue;
            }

            let sample = stats.take();
            let rate = |count: u64| count as f64 / elapsed;

            println!(
                "[FPS] update_cb={:6.1} | mpv_frame={:6.1} | render={:6.1} | overwrite={:6.1}/s | ui_image={:6.1} | before={:6.1} | after={:6.1}",
                rate(sample.update_cb),
                rate(sample.mpv_frame),
                rate(sample.render),
                rate(sample.overwrite),
                rate(sample.ui_image),
                rate(sample.before),
                rate(sample.after),
            );
            println!("[AvgMax] A:{:?} B:{:?} C:{:?} D:{:?} E:{:?} F:{:?}",
                stats.a.agg(),
                stats.b.agg(),
                stats.c.agg(),
                stats.d.agg(),
                stats.e.agg(),
                stats.f.agg(),
            )
        }
    });

    (stop, handle)
}

// --- libmpv FFI 定義（v0.42.0 の render.h / render_d3d11.h に一致） ---

#[repr(C)]
struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvRenderContext {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvRenderParam {
    param_type: c_int,
    data: *mut c_void,
}

/// mpv_d3d11_init_params。mpv がデバイスに自分で参照を追加する（ヘッダーに明記）。
#[repr(C)]
struct MpvD3d11InitParams {
    device: *mut c_void,
}

/// mpv_d3d11_fbo。メンバーは tex だけ。サイズは mpv がテクスチャの desc から取得する。
#[repr(C)]
struct MpvD3d11Fbo {
    tex: *mut c_void,
}

const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;
const MPV_FORMAT_STRING: c_int = 1;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_D3D11_INIT_PARAMS: c_int = 21;
const MPV_RENDER_PARAM_D3D11_FBO: c_int = 22;
const MPV_RENDER_UPDATE_FRAME: u64 = 1 << 0;

const OBS_HWDEC_CURRENT: u64 = 1;
const OBS_HW_PIXELFORMAT: u64 = 2;
const OBS_VIDEO_FORMAT: u64 = 3;

// 使っていない render API とその理由（v0.42.0 で調査）
// - MPV_RENDER_PARAM_ADVANCED_CONTROL：使わない。指定すると更新コールバックのたびに update を呼ぶ
//   義務が生じ、レンダースレッドがコアを待つと本当にデッドロックする。direct rendering などの
//   利点は未評価。指定しなければ update は任意（render.h）。
// - MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME：既定値 (1) のまま。render は表示時刻まで
//   ブロックするが、D3D11 版の done_frame が待ちの前に ra_d3d11_flush を呼ぶので、
//   mpv の GPU 処理は待ちに入る前に提出済み。0 にして自前で待っても得るものがない。
// - MPV_RENDER_PARAM_SKIP_RENDERING：使わない。サイズ 0 にならない（上記）ので不要。
// - MPV_RENDER_PARAM_DEPTH：省略。テクスチャ形式のビット深度（8bit）が使われる。

struct MpvApi {
    _lib: Library,
    mpv_create: unsafe extern "C" fn() -> *mut MpvHandle,
    mpv_set_option_string:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
    mpv_initialize: unsafe extern "C" fn(*mut MpvHandle) -> c_int,
    mpv_command: unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int,
    mpv_observe_property:
        unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int,
    mpv_wait_event: unsafe extern "C" fn(*mut MpvHandle, c_double) -> *mut MpvEvent,
    mpv_render_context_create:
        unsafe extern "C" fn(*mut *mut MpvRenderContext, *mut MpvHandle, *mut MpvRenderParam) -> c_int,
    mpv_render_context_set_update_callback:
        unsafe extern "C" fn(*mut MpvRenderContext, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    mpv_render_context_update: unsafe extern "C" fn(*mut MpvRenderContext) -> u64,
    mpv_render_context_render: unsafe extern "C" fn(*mut MpvRenderContext, *mut MpvRenderParam) -> c_int,
    mpv_render_context_report_swap: unsafe extern "C" fn(*mut MpvRenderContext),
    mpv_render_context_free: unsafe extern "C" fn(*mut MpvRenderContext),
    mpv_terminate_destroy: unsafe extern "C" fn(*mut MpvHandle),
}

impl MpvApi {
    unsafe fn load() -> Result<Self, libloading::Error> {
        let lib = unsafe { Library::new("libmpv-2.dll").or_else(|_| Library::new("mpv-2.dll"))? };
        unsafe {
            let mpv_create: Symbol<unsafe extern "C" fn() -> *mut MpvHandle> =
                lib.get(b"mpv_create\0")?;
            let mpv_set_option_string: Symbol<
                unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
            > = lib.get(b"mpv_set_option_string\0")?;
            let mpv_initialize: Symbol<unsafe extern "C" fn(*mut MpvHandle) -> c_int> =
                lib.get(b"mpv_initialize\0")?;
            let mpv_command: Symbol<
                unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int,
            > = lib.get(b"mpv_command\0")?;
            let mpv_observe_property: Symbol<
                unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int,
            > = lib.get(b"mpv_observe_property\0")?;
            let mpv_wait_event: Symbol<
                unsafe extern "C" fn(*mut MpvHandle, c_double) -> *mut MpvEvent,
            > = lib.get(b"mpv_wait_event\0")?;
            let mpv_render_context_create: Symbol<
                unsafe extern "C" fn(
                    *mut *mut MpvRenderContext,
                    *mut MpvHandle,
                    *mut MpvRenderParam,
                ) -> c_int,
            > = lib.get(b"mpv_render_context_create\0")?;
            let mpv_render_context_set_update_callback: Symbol<
                unsafe extern "C" fn(
                    *mut MpvRenderContext,
                    Option<unsafe extern "C" fn(*mut c_void)>,
                    *mut c_void,
                ),
            > = lib.get(b"mpv_render_context_set_update_callback\0")?;
            let mpv_render_context_update: Symbol<
                unsafe extern "C" fn(*mut MpvRenderContext) -> u64,
            > = lib.get(b"mpv_render_context_update\0")?;
            let mpv_render_context_render: Symbol<
                unsafe extern "C" fn(*mut MpvRenderContext, *mut MpvRenderParam) -> c_int,
            > = lib.get(b"mpv_render_context_render\0")?;
            let mpv_render_context_report_swap: Symbol<
                unsafe extern "C" fn(*mut MpvRenderContext),
            > = lib.get(b"mpv_render_context_report_swap")?;
            let mpv_render_context_free: Symbol<unsafe extern "C" fn(*mut MpvRenderContext)> =
                lib.get(b"mpv_render_context_free\0")?;
            let mpv_terminate_destroy: Symbol<unsafe extern "C" fn(*mut MpvHandle)> =
                lib.get(b"mpv_terminate_destroy\0")?;

            Ok(Self {
                mpv_create: *mpv_create,
                mpv_set_option_string: *mpv_set_option_string,
                mpv_initialize: *mpv_initialize,
                mpv_command: *mpv_command,
                mpv_observe_property: *mpv_observe_property,
                mpv_wait_event: *mpv_wait_event,
                mpv_render_context_create: *mpv_render_context_create,
                mpv_render_context_set_update_callback: *mpv_render_context_set_update_callback,
                mpv_render_context_update: *mpv_render_context_update,
                mpv_render_context_render: *mpv_render_context_render,
                mpv_render_context_report_swap: *mpv_render_context_report_swap,
                mpv_render_context_free: *mpv_render_context_free,
                mpv_terminate_destroy: *mpv_terminate_destroy,
                _lib: lib,
            })
        }
    }
}

// --- スレッド間共有ユーティリティ ---

static TIMER: OnceLock<Instant> = OnceLock::new();

/// 生ポインタをスレッドへ渡すためのラッパー。共有参照で使う箇所はないので Sync は実装しない。
struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

impl<T> Clone for SendPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for SendPtr<T> {}

impl<T> SendPtr<T> {
    fn get(&self) -> *mut T {
        self.0
    }
}

fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | (height as u64)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// レンダースレッドを起こす理由（新フレーム・リサイズ・終了）をまとめる
struct RenderSignal {
    state: Mutex<WakeFlags>,
    condvar: Condvar,
    target_size: AtomicU64,
    stats: Arc<FpsCounters>,
}

#[derive(Default)]
struct WakeFlags {
    frame_dirty: bool,
    pending_swaps: u64,
    last_resize_at: Option<Instant>,
    shutdown: bool,
}

impl RenderSignal {
    fn new(width: u32, height: u32, stats: Arc<FpsCounters>) -> Self {
        Self {
            state: Mutex::new(WakeFlags::default()),
            condvar: Condvar::new(),
            target_size: AtomicU64::new(pack_size(width, height)),
            stats,
        }
    }

    fn target(&self) -> (u32, u32) {
        unpack_size(self.target_size.load(Ordering::Acquire))
    }

    /// mpv の更新コールバックから呼ばれる。mpv の API は呼ばない（render.h の制約）。
    fn notify_frame(&self) {
        self.stats.update_cb.fetch_add(1, Ordering::Relaxed);
        self.state.lock().unwrap().frame_dirty = true;
        self.condvar.notify_one();
    }

    /// Slint の AfterRendering から呼ぶ（メインスレッド）。
    /// render.h の制約（mpv_render_* は同時に1つまで）を守るため、
    /// mpv_render_context_report_swap() はここでは呼ばず、レンダースレッドに委ねる。
    fn notify_swap(&self) {
        let mut st = self.state.lock().unwrap();
        st.pending_swaps = st.pending_swaps.saturating_add(1);
        self.condvar.notify_one();
    }

    /// 毎フレーム BeforeRendering から呼ばれる。サイズが変わらなければアトミック操作 1 回で終わる。
    fn notify_resize(&self, width: u32, height: u32) {
        let packed = pack_size(width, height);
        if self.target_size.swap(packed, Ordering::AcqRel) != packed {
            self.state.lock().unwrap().last_resize_at = Some(Instant::now());
            self.condvar.notify_one();
        }
    }

    fn notify_shutdown(&self) {
        self.state.lock().unwrap().shutdown = true;
        self.condvar.notify_one();
    }

    /// 起床理由 (frame_dirty, report_swap, resize_due) を返す。shutdown 時は None。
    /// immediate が真なら、起床理由がなくても待たずに返る。
    fn wait(&self, immediate: bool) -> Option<(bool, u64, bool)> {
        let mut st = self.state.lock().unwrap();
        loop {
            if st.shutdown {
                return None;
            }
            let last_resize_at = st.last_resize_at;
            let idle = !(st.frame_dirty || st.pending_swaps > 0 || immediate);
            let resize_due = match last_resize_at {
                Some(at) => {
                    let elapsed = at.elapsed();
                    if elapsed >= RESIZE_DEBOUNCE {
                        true
                    } else if idle {
                        st = self
                            .condvar
                            .wait_timeout(st, RESIZE_DEBOUNCE - elapsed)
                            .unwrap()
                            .0;
                        continue;
                    } else {
                        false
                    }
                }
                None if idle => {
                    st = self.condvar.wait(st).unwrap();
                    continue;
                }
                None => false,
            };
            if resize_due {
                st.last_resize_at = None;
            }
            return Some((
                std::mem::take(&mut st.frame_dirty),
                std::mem::take(&mut st.pending_swaps),
                resize_due,
            ));
        }
    }
}

unsafe extern "C" fn on_mpv_render_update(ctx: *mut c_void) {
    let signal = unsafe { &*(ctx as *const RenderSignal) };
    signal.notify_frame();
    signal.stats.b.report();
    signal.stats.c.set();
}

// --- ゼロコピー共有テクスチャ・共有フェンス生成 ---

// D3D11 側の作成条件（v0.42.0 の render_d3d11.h / ra_d3d11_wrap_tex で確認）
// - mpv の要件：2D、USAGE_DEFAULT、BIND_RENDER_TARGET、ミップ 1、配列 1、マルチサンプルなし、
//   sRGB 以外。R8G8B8A8_UNORM は対応形式。
// - BIND_SHADER_RESOURCE は D3D12 側でサンプリングするのに必要（無いと D3D12 側に
//   DENY_SHADER_RESOURCE が付く）。そのせいで mpv は毎フレーム包み直すたびに SRV も作るとみられるが、
//   外せないので受け入れる。
// - mpv は包み（ra_tex）を done_frame で毎フレーム解放し、テクスチャへの参照を保持しない。
//
// D3D12 / wgpu 側
// - wgpu の用途は TEXTURE_BINDING | RENDER_ATTACHMENT の両方が必須。Slint の
//   Image::try_from(wgpu::Texture) は、どちらかが欠けると TextureImportError::InvalidUsage を返す（実際に発生）。
// - 初期状態は RESOURCE と宣言する。実際の D3D12 状態は COMMON だが、読み取り専用の状態へは
//   暗黙に昇格し、ExecuteCommandLists の完了時に COMMON へ自動で戻るので、明示的なバリアは不要。
//   ただし Slint が RENDER_ATTACHMENT としてこのテクスチャに書き込むことがあれば、状態の宣言がずれる
//   （書き込むかどうかは未確認。D3D12 デバッグレイヤーで警告が出たら見直すこと）。
// - texture_from_raw は ID3D12Resource を値で受け取り、その参照は wgpu テクスチャのものになる。
//   共有ハンドルで開いたリソースは元の D3D11 テクスチャとは独立した参照なので、
//   リサイズ時に旧 D3D11 テクスチャをすぐ解放しても、Slint が表示中の旧フレームは有効なまま。
fn create_shared_buffer(
    d3d11_device: &ID3D11Device,
    d3d12_device: &ID3D12Device,
    wgpu_device: &wgpu::Device,
    width: u32,
    height: u32,
) -> windows::core::Result<(ID3D11Texture2D, wgpu::Texture)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
    };

    let mut d3d11_texture: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d11_device.CreateTexture2D(&desc, None, Some(&mut d3d11_texture))?;
    }
    let d3d11_texture = d3d11_texture.unwrap();

    let dxgi_resource: IDXGIResource1 = d3d11_texture.cast()?;
    let shared_handle: HANDLE = unsafe {
        dxgi_resource.CreateSharedHandle(
            None,
            (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
            PCWSTR::null(),
        )?
    };

    let mut d3d12_resource: Option<ID3D12Resource> = None;
    let open_res = unsafe { d3d12_device.OpenSharedHandle(shared_handle, &mut d3d12_resource) };
    let _ = unsafe { CloseHandle(shared_handle) };
    open_res?;

    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let hal_texture = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(
            d3d12_resource.unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureDimension::D2,
            size,
            1,
            1,
        )
    };

    let wgpu_texture = unsafe {
        wgpu_device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("mpv_zerocopy_frame"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
            wgpu::TextureUses::RESOURCE,
        )
    };

    Ok((d3d11_texture, wgpu_texture))
}

fn create_triple_buffers(
    d3d11_device: &ID3D11Device,
    d3d12_device: &ID3D12Device,
    wgpu_device: &wgpu::Device,
    (width, height): (u32, u32),
) -> windows::core::Result<([ID3D11Texture2D; 3], [wgpu::Texture; 3])> {
    let (d0, w0) = create_shared_buffer(d3d11_device, d3d12_device, wgpu_device, width, height)?;
    let (d1, w1) = create_shared_buffer(d3d11_device, d3d12_device, wgpu_device, width, height)?;
    let (d2, w2) = create_shared_buffer(d3d11_device, d3d12_device, wgpu_device, width, height)?;
    Ok(([d0, d1, d2], [w0, w1, w2]))
}

/// D3D11 で共有フェンスを作り、D3D12 で開く。シグナルと待機はどちらの API からもできる。
/// ただし値は単調増加でなければならないので、向きごとに別のフェンスを使う。
fn create_shared_fence(
    d3d11_device: &ID3D11Device5,
    d3d12_device: &ID3D12Device,
) -> windows::core::Result<(ID3D11Fence, ID3D12Fence)> {
    let mut d3d11_fence: Option<ID3D11Fence> = None;
    unsafe {
        d3d11_device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut d3d11_fence)?;
    }
    let d3d11_fence = d3d11_fence.unwrap();

    let handle = unsafe { d3d11_fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())? };
    let mut d3d12_fence: Option<ID3D12Fence> = None;
    let open_res = unsafe { d3d12_device.OpenSharedHandle(handle, &mut d3d12_fence) };
    let _ = unsafe { CloseHandle(handle) };
    open_res?;

    Ok((d3d11_fence, d3d12_fence.unwrap()))
}

// --- トリプルバッファのスロット管理（レンダースレッド ⇔ UI スレッド） ---
//
// 3 スロットの状態は「表示中」「受け渡し待ち（pending）」「それ以外（書き込み可）」の 3 つ。
// pending は常に最新の 1 枚だけを持つ。UI が受け取る前に次のフレームが届いたら置き換え、
// 古い方は一度も表示されずに捨てられる（最新フレーム優先）。
// 表示状態と pending は必ず同じ Mutex の中で更新する。別々のアトミック変数に分けると、
// UI が pending を取り出してから表示状態を更新するまでの間に、レンダースレッドが
// そのスロットを空きと判断して上書きする競合が起きる（旧版で実際にあった問題）。

struct PendingFrame {
    index: usize,
    /// frame_fence がこの値に達すると mpv の書き込みが完了している
    frame_value: u64,
}

struct SlotState {
    generation: u64,
    textures: [wgpu::Texture; 3],
    /// read_fence がこの値に達すると、そのスロットを D3D12 側が読み終えている
    read_release: [u64; 3],
    displayed: Option<(u64, usize)>,
    pending: Option<PendingFrame>,
}

impl SlotState {
    /// 表示中でも受け渡し待ちでもないスロットと、書き込み前に待つべき read_fence の値を返す
    fn acquire_write_slot(&self) -> (usize, u64) {
        let displayed = self
            .displayed
            .and_then(|(generation, index)| (generation == self.generation).then_some(index));
        let pending = self.pending.as_ref().map(|p| p.index);
        // 3 スロットから最大 2 つを除外するので必ず見つかる
        let mut cand_slot = usize::MAX;
        let mut cand_release = u64::MAX;

        for i in 0..3 {
            if Some(i) != displayed && Some(i) != pending && self.read_release[i] < cand_release {
                cand_slot = i;
                cand_release = self.read_release[i];
            }
        }
        (cand_slot, cand_release)
    }
}

// --- UI スレッド側の状態 ---
//
// UI スレッドだけが使う状態（slint::Image は Send ではない）を thread_local にまとめる。
// invoke_from_event_loop に渡すのは何もキャプチャしない関数なので、パイプラインの破棄後に
// 古い呼び出しが残っていても、UI_STATE が None か新しい状態を見るだけで安全に終わる
// （古い呼び出しが旧デバイスのテクスチャをキャッシュに入れてしまう問題は起きない）。

struct UiState {
    app: Weak<AppWindow>,
    slots: Arc<Mutex<SlotState>>,
    queue: ID3D12CommandQueue,
    frame_fence: ID3D12Fence,
    read_fence: ID3D12Fence,
    read_value: u64,
    images: Option<(u64, [Image; 3])>,
    stats: Arc<FpsCounters>,
}

thread_local! {
    static UI_STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

/// レンダースレッドから invoke_from_event_loop で呼ばれる
fn present_pending_frame() {
    UI_STATE.with_borrow_mut(|ui| {
        let Some(ui) = ui.as_mut() else {
            return;
        };
        let Some(app) = ui.app.upgrade() else {
            return;
        };

        ui.stats.d.report();

        let release_value = ui.read_value + 1;
        let (generation, frame, new_textures) = {
            let mut st = ui.slots.lock().unwrap();
            let Some(frame) = st.pending.take() else {
                return;
            };
            let generation = st.generation;
            // pending の取り出し、表示スロットの更新、旧表示スロットの解放値の設定を同一ロック内で行う
            if let Some((prev_generation, prev_index)) =
                st.displayed.replace((generation, frame.index))
            {
                if prev_generation == generation {
                    st.read_release[prev_index] = release_value;
                }
            }
            // テクスチャの clone と Image の取り込みは世代（リサイズ）が変わったときだけ
            let new_textures = match &ui.images {
                Some((cached, _)) if *cached == generation => None,
                _ => Some(st.textures.clone()),
            };
            (generation, frame, new_textures)
        };

        ui.read_value = release_value;
        // 戻り値は確認しない。正常なキューでこれらが失敗するのは Slint 自身のデバイスが失われたときだけで、
        // そのデバイスはこちらで作り直せない（回復は Slint の Teardown → Setup 任せ）。
        // D3D11 側が read_fence を待ち続けることになっても、GPU 上の待ちなので CPU はハングしない。
        unsafe {
            // ここまでに提出済みの全 Slint フレーム（旧表示スロットの読み取りを含む）の完了を通知
            let _ = ui.queue.Signal(&ui.read_fence, release_value);
            // 以降の Slint の提出は、mpv の書き込み完了を GPU 上で待つ
            let _ = ui.queue.Wait(&ui.frame_fence, frame.frame_value);
        }

        if let Some(textures) = new_textures {
            let images =
                textures.map(|t| Image::try_from(t).expect("wgpu::Texture import failed"));
            ui.images = Some((generation, images));
        }
        let (_, images) = ui.images.as_ref().unwrap();
        app.set_video_frame(images[frame.index].clone());
        ui.stats.e.set();
        ui.stats.ui_image.fetch_add(1, Ordering::Relaxed);
    });
}

// --- 専用レンダースレッド ---
//
// render.h のスレッド制約（v0.42.0 で確認）
// - mpv_render_* は同時に 1 つしか呼べない。このスレッドの外で呼ぶのは create（起動前）と free（join 後）だけ。
// - レンダースレッドは、他の libmpv 関数を使うスレッドを待ってはいけない。ここで取るロックは
//   RenderSignal と slots だけで、UI スレッドはそれを持ったまま mpv を呼ばない。
//   invoke_from_event_loop はブロックしない。
// - mpv_render_* の実行中は、他のスレッドがイミディエイトコンテキストを使ってはいけない。
//   イミディエイトコンテキストを使うのはこのスレッドだけ（テクスチャ作成はデバイスのメソッドなので対象外）。
// - mpv はイミディエイトコンテキストの状態を元に戻さない。こちらは状態を一切設定しない
//   （Wait / Signal / Flush のみ）ので、ClearState の初期値という要件を満たす。
// - d3d11va のデコードは mpv のデコーダスレッドが同じデバイスで行い、マルチスレッド保護も mpv が有効にする。
//   そのためこちらで SetMultithreadProtected を呼ぶ必要はない。SINGLETHREADED では作らないこと。

struct RenderThreadArgs {
    api: Arc<MpvApi>,
    render_ctx: SendPtr<MpvRenderContext>,
    signal: Arc<RenderSignal>,
    slots: Arc<Mutex<SlotState>>,
    d3d11_device: ID3D11Device,
    d3d11_context: ID3D11DeviceContext4,
    frame_fence: ID3D11Fence,
    read_fence: ID3D11Fence,
    d3d12_device: ID3D12Device,
    wgpu_device: wgpu::Device,
    textures: [ID3D11Texture2D; 3],
    size: (u32, u32),
}

fn has_new_frame(
    api: &MpvApi,
    render_ctx: *mut MpvRenderContext,
    stats: &FpsCounters,
) -> bool {
    let flags = unsafe { (api.mpv_render_context_update)(render_ctx) };
    let has_frame = flags & MPV_RENDER_UPDATE_FRAME != 0;
    if has_frame {
        stats.mpv_frame.fetch_add(1, Ordering::Relaxed);
    }
    has_frame
}

fn run_render_thread(args: RenderThreadArgs) {
    let RenderThreadArgs {
        api,
        render_ctx,
        signal,
        slots,
        d3d11_device,
        d3d11_context,
        frame_fence,
        read_fence,
        d3d12_device,
        wgpu_device,
        mut textures,
        mut size,
    } = args;

    let render_ctx = render_ctx.get();
    let mut frame_value: u64 = 0;
    // 起動直後・デバイス再作成直後は、新フレームが無くても（一時停止中でも）現フレームを描く。
    // render は新フレームが無ければ前のフレームを描き直し、前のフレームも無ければ黒を描く（vo_libmpv.c）。
    let mut force_render = true;

    // 最小化中も描画を続ける（Slint からサイズ 0 が来ないので検出できない）。
    // 正しさへの影響はない：UI 側の Signal / Wait は D3D12 キューへの操作なので、
    // Slint が描画を提出していなくても処理され、read_fence は進み続ける。
    // 将来、省電力のために止める案：winit のイベント（Occluded / サイズ 0）を直接受け取る。
    // ただし Slint wgpu_30 構成での API と、Windows での通知のされ方は未確認。消費電力を測ってから判断すること。
    loop {
        let Some((frame_dirty, pending_swaps, resize_due)) = signal.wait(force_render) else {
            return;
        };

        signal.stats.a.report();
        // - mpv_render_context_report_swap：Slint の AfterRendering ごとに、レンダースレッドから呼ぶ。
        //   [v0.42.0 の実装]
        //   flip_count は vo_libmpv.c の flip_page で、VO を止めるためだけに使われる。時刻は渡さない。
        //   draw_frame で expected_flip_count = flip_count + 1 になり、flip_page は次の報告まで待つ。
        //   ただし、一度も呼ばれていない（flip_count == 0）なら待たない。
        //   [呼ばなかった場合の問題（実測）]
        //   VO の速さが制限されないので、表示時刻に遅れるフレームが出ない。その結果、
        //   vo.c の「描く前に捨てる」処理が働かず、240fps の動画を全フレーム描いていた。
        //   描いたフレームの約半分は表示前に上書きされ（overwrite 約90〜120/s）、
        //   iGPU の 3D エンジンが飽和して、表示が約60fps まで落ちた。
        //   [呼ぶ場合]
        //   VO は Slint の描画回数（vsync で上限が決まる。実測で 119 が頭打ち）で回る。
        //   遅れたフレームは mpv が描く前に捨てる（mpv.exe と同じ振る舞い）。
        //   [制約]
        //   - render.h：mpv_render_* は同時に1つまで → メインスレッドでは通知だけ行う。
        //   - render.h：呼ぶなら一貫して呼ぶ → AfterRendering では条件を付けずに毎回通知する。
        //   - Slint が描画しない間（最小化中など）は、flip_page がフレームごとに 200ms の上限で抜ける。
        //     表示されていない間なので許容する。
        for _ in 0..pending_swaps {
            unsafe { (api.mpv_render_context_report_swap)(render_ctx) };
        }
        signal.stats.b.set();

        let mut should_render = std::mem::take(&mut force_render);

        let target = signal.target();
        if resize_due && size != target {
            // 有効なサイズでの作成が失敗するのはメモリ不足かデバイスロストのときだけで、回復できない
            let (new_textures, new_wgpu_textures) =
                create_triple_buffers(&d3d11_device, &d3d12_device, &wgpu_device, target)
                    .expect("create_triple_buffers failed");
            {
                let mut st = slots.lock().unwrap();
                st.generation += 1;
                st.textures = new_wgpu_textures;
                st.read_release = [0; 3];
                st.pending = None;
            }
            textures = new_textures;
            size = target;
            should_render = true;
        }

        if frame_dirty && has_new_frame(&api, render_ctx, &signal.stats) {
            should_render = true;
        }
        if !should_render {
            continue;
        }

        let (index, read_release) = slots.lock().unwrap().acquire_write_slot();

        let mut fbo = MpvD3d11Fbo {
            tex: textures[index].as_raw(),
        };
        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_D3D11_FBO,
                data: (&mut fbo as *mut MpvD3d11Fbo).cast(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];

        let completed_before = unsafe { read_fence.GetCompletedValue() };
        let pending = if completed_before < read_release { "WAIT_PENDING" } else { "released" };

        frame_value += 1;
        unsafe {
            // Wait / Signal が失敗するのはデバイスロスト時のみ。以降の描画は無意味なのでスレッドを終了する。
            // Teardown が来れば join はすぐ戻る。新しい呼び出しは増えないので性能への影響もない。
            // D3D12 側がこのスロットを読み終えるまで GPU 上で待つ（CPU はブロックしない）
            if d3d11_context.Wait(&read_fence, read_release).is_err() {
                return;
            }
            let started = Instant::now();

            let rc = (api.mpv_render_context_render)(
                render_ctx,
                params.as_mut_ptr(),
            );

            let elapsed = started.elapsed();

            let completed_after = read_fence.GetCompletedValue();

            assert!(rc >= 0, "mpv_render_context_render failed: {rc}");

            println!(
                "[TIMING] mpv_render_context_render = {:.3} ms, index = {index}, read_release = {read_release}, completed_before = {completed_before}({pending}), completed_after = {completed_after}",
                elapsed.as_secs_f64() * 1000.0
            );
            assert!(rc >= 0, "mpv_render_context_render failed: {rc}");
            signal.stats.render.fetch_add(1, Ordering::Relaxed);

            if d3d11_context.Signal(&frame_fence, frame_value).is_err() {
                return;
            }

            signal.stats.c.report();

            d3d11_context.Flush();
        }

        // pending が存在した場合は古いフレームを置き換える。UI 起床要求は既にキュー済み。
        let overwritten = {
            let mut st = slots.lock().unwrap();
            st.pending
                .replace(PendingFrame {
                    index,
                    frame_value,
                })
                .is_some()
        };

        if overwritten {
            signal.stats.overwrite.fetch_add(1, Ordering::Relaxed);
        } else {
            signal.stats.d.set();
            let _ = slint::invoke_from_event_loop(present_pending_frame);
        }
    }
}

// --- ライフサイクル管理（mpv 本体と描画パイプラインの分離） ---

struct MpvCore {
    api: Arc<MpvApi>,
    mpv: SendPtr<MpvHandle>,
    event_thread: Option<JoinHandle<()>>,
}

impl Drop for MpvCore {
    fn drop(&mut self) {
        // render context は、これより前に free 済みでなければならない（render.h：守らないと未定義動作）。
        // main で RenderPipeline を明示的に先に破棄している。
        // quit → MPV_EVENT_SHUTDOWN でイベントスレッドを終了させ、join の後に破棄する
        // （mpv_wait_event の最中に破棄しないため）。
        let quit_args = [c"quit".as_ptr(), std::ptr::null()];
        unsafe {
            (self.api.mpv_command)(self.mpv.get(), quit_args.as_ptr());
        }
        if let Some(handle) = self.event_thread.take() {
            let _ = handle.join();
        }
        unsafe {
            (self.api.mpv_terminate_destroy)(self.mpv.get());
        }
    }
}

struct RenderPipeline {
    api: Arc<MpvApi>,
    render_ctx: SendPtr<MpvRenderContext>,
    signal: Arc<RenderSignal>,
    render_thread: Option<JoinHandle<()>>,
}

impl Drop for RenderPipeline {
    fn drop(&mut self) {
        // 更新コールバックはあえて解除しない（v0.42.0 で確認）。
        // - ここで set_update_callback を呼ぶと、レンダースレッドの mpv_render_* と同時実行になりうる
        //   （render.h が禁止）。
        // - free の途中でもコールバックは呼ばれうる（free 内の mp_dispatch_queue_process）。
        //   update_lock が破棄されるのは free の最後なので、free が戻った後は呼ばれない。
        // - コールバックが参照する signal はこの構造体のフィールドで、drop() の本体が終わった後に破棄される。
        //   よって free の完了まで生きている。コールバックは mpv の API を呼ばないので、free 中に呼ばれても安全。
        self.signal.notify_shutdown();
        if let Some(handle) = self.render_thread.take() {
            let _ = handle.join();
        }
        // VO が使用中なら、free は映像を強制的に無効にし、VO の終了まで dispatch を処理しながら待つ
        // （UI スレッドから呼んでもデッドロックしない）。この副作用は main の Teardown のコメントを参照。
        unsafe {
            (self.api.mpv_render_context_free)(self.render_ctx.get());
        }
    }
}

unsafe fn extract_prop_string(prop: &MpvEventProperty) -> String {
    if prop.format == MPV_FORMAT_STRING && !prop.data.is_null() {
        let str_ptr = unsafe { *(prop.data as *const *const c_char) };
        if !str_ptr.is_null() {
            let s = unsafe { CStr::from_ptr(str_ptr) }.to_string_lossy();
            if !s.is_empty() {
                return s.into_owned();
            }
        }
    }
    "none".to_string()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let video_path = std::env::args()
        .nth(1)
        .expect("Usage: cargo run -- <path_to_video>");
    let video_path_cstr = CString::new(video_path)?;

    // FPSレポーターは RenderingSetup より前に起動し、Teardown / Setup をまたいで集計する。
    let fps_stats = Arc::new(FpsCounters::default());
    let (fps_stop, fps_reporter) = spawn_fps_reporter(fps_stats.clone());

    TIMER.set(Instant::now()).ok().unwrap();

    let mut wgpu_settings = WGPUSettings::default();
    wgpu_settings.backends = wgpu::Backends::DX12;

    slint::BackendSelector::new()
        .require_wgpu_30(WGPUConfiguration::Automatic(wgpu_settings))
        .select()?;

    let app = AppWindow::new()?;
    let app_weak = app.as_weak();

    let api = Arc::new(unsafe { MpvApi::load().expect("Failed to load libmpv-2.dll") });
    let mpv = unsafe { (api.mpv_create)() };
    assert!(!mpv.is_null(), "mpv_create failed");

    unsafe {
        (api.mpv_set_option_string)(mpv, c"vo".as_ptr(), c"libmpv".as_ptr());
        (api.mpv_set_option_string)(mpv, c"hwdec".as_ptr(), c"auto".as_ptr());
        // (api.mpv_set_option_string)(mpv, c"video-sync".as_ptr(), c"display-resample".as_ptr());
        // (api.mpv_set_option_string)(mpv, c"terminal".as_ptr(), c"yes".as_ptr());
        // (api.mpv_set_option_string)(mpv, c"msg-level".as_ptr(), c"vo=v".as_ptr());
        assert_eq!((api.mpv_initialize)(mpv), 0, "mpv_initialize failed");

        (api.mpv_observe_property)(
            mpv,
            OBS_HWDEC_CURRENT,
            c"hwdec-current".as_ptr(),
            MPV_FORMAT_STRING,
        );
        (api.mpv_observe_property)(
            mpv,
            OBS_HW_PIXELFORMAT,
            c"video-params/hw-pixelformat".as_ptr(),
            MPV_FORMAT_STRING,
        );
        (api.mpv_observe_property)(
            mpv,
            OBS_VIDEO_FORMAT,
            c"video-format".as_ptr(),
            MPV_FORMAT_STRING,
        );
        (api.mpv_observe_property)(
            mpv,
            5,
            c"estimated-vf-fps".as_ptr(),
            MPV_FORMAT_STRING,
        );
    }

    let mpv_send = SendPtr(mpv);

    let event_thread = {
        let api = api.clone();
        let app_weak = app_weak.clone();
        std::thread::spawn(move || {
            let mpv_ptr = mpv_send.get();
            let mut hwdec_current = "none".to_string();
            let mut hw_pixfmt = "none".to_string();
            let mut video_format = "none".to_string();
            let mut fps = "none".to_string();

            loop {
                let ev = unsafe { (api.mpv_wait_event)(mpv_ptr, -1.0) };
                if ev.is_null() {
                    break;
                }
                let event = unsafe { &*ev };
                match event.event_id {
                    MPV_EVENT_SHUTDOWN => break,
                    MPV_EVENT_PROPERTY_CHANGE if !event.data.is_null() => {
                        let prop = unsafe { &*(event.data as *const MpvEventProperty) };
                        let val = unsafe { extract_prop_string(prop) };
                        match event.reply_userdata {
                            OBS_HWDEC_CURRENT => hwdec_current = val,
                            OBS_HW_PIXELFORMAT => hw_pixfmt = val,
                            OBS_VIDEO_FORMAT => video_format = val,
                            5 => fps= val,
                            _ => {}
                        }

                        let status = format!(
                            "hwdec: {hwdec_current} | hw-pixfmt: {hw_pixfmt} | codec: {video_format} | estimated-vf-fps: {fps}"
                        );
                        println!("[mpv] {status}");

                        let app_ui = app_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = app_ui.upgrade() {
                                app.set_hwdec_debug_text(status.into());
                            }
                        });
                    }
                    _ => {}
                }
            }
        })
    };

    // mpv のコアは RenderingTeardown をまたいで生存させる。ただし再生位置を保ったまま映像を続けられるわけではない
    // （Teardown のコメントを参照）。
    let mpv_core = MpvCore {
        api: api.clone(),
        mpv: mpv_send,
        event_thread: Some(event_thread),
    };

    // 終了時に render context を mpv のコアより先に確実に解放するため、クロージャの外にも持たせる
    // （drop(app) で通知クロージャが破棄されることに頼らない）。
    let pipeline: Rc<RefCell<Option<RenderPipeline>>> = Rc::default();
    let pipeline_notifier = pipeline.clone();
    let mut initial_load_done = false;

    app.window().set_rendering_notifier(move |state, graphics_api| match state {
        RenderingState::RenderingSetup => {
            let GraphicsAPI::WGPU30 { device, queue, .. } = graphics_api else {
                panic!("Expected WGPU30 backend");
            };
            let wgpu_device = device.clone();

            let (d3d12_device, d3d12_queue): (ID3D12Device, ID3D12CommandQueue) = unsafe {
                let hal_device = wgpu_device
                    .as_hal::<wgpu::hal::api::Dx12>()
                    .expect("wgpu backend is not DX12");
                let hal_queue = queue
                    .as_hal::<wgpu::hal::api::Dx12>()
                    .expect("wgpu backend is not DX12");
                (hal_device.raw_device().clone(), hal_queue.as_raw().clone())
            };

            let luid = unsafe { d3d12_device.GetAdapterLuid() };
            let dxgi_factory: IDXGIFactory4 =
                unsafe { CreateDXGIFactory1().expect("CreateDXGIFactory1 failed") };
            let adapter: IDXGIAdapter1 = unsafe {
                dxgi_factory
                    .EnumAdapterByLuid(luid)
                    .expect("EnumAdapterByLuid failed")
            };

            // 作成フラグ
            // - D3D11_CREATE_DEVICE_VIDEO_SUPPORT：不要。このフラグなしで d3d11va が有効になることを実機で確認した
            //   （hwdec: d3d11va / hw-pixfmt: nv12）。
            // - D3D11_CREATE_DEVICE_SINGLETHREADED：付けてはいけない（d3d11va がマルチスレッド保護を必要とする）。
            // - BGRA_SUPPORT：元の実装を引き継いだもの。必要かどうかは未調査。
            let mut d3d11_device: Option<ID3D11Device> = None;
            let mut d3d11_context: Option<ID3D11DeviceContext> = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d11_device),
                    None,
                    Some(&mut d3d11_context),
                )
                .expect("D3D11CreateDevice failed");
            }
            let d3d11_device = d3d11_device.unwrap();
            let d3d11_context: ID3D11DeviceContext4 = d3d11_context
                .unwrap()
                .cast()
                .expect("ID3D11DeviceContext4 unsupported");
            let d3d11_device5: ID3D11Device5 =
                d3d11_device.cast().expect("ID3D11Device5 unsupported");

            // D3D11 → D3D12：mpv の書き込み完了
            let (frame_fence11, frame_fence12) =
                create_shared_fence(&d3d11_device5, &d3d12_device)
                    .expect("create_shared_fence (frame) failed");
            // D3D12 → D3D11：Slint の読み取り完了
            let (read_fence11, read_fence12) =
                create_shared_fence(&d3d11_device5, &d3d12_device)
                    .expect("create_shared_fence (read) failed");

            let app = app_weak.upgrade().expect("AppWindow dropped during setup");
            // Setup の時点でウィンドウサイズがまだ 0 でありうるかは未確認なので、元の実装の代替サイズを残す。
            // 実際のサイズは最初の BeforeRendering で通知され、デバウンス後に作り直される。
            let init_size = {
                let s = app.window().size();
                if s.width > 0 && s.height > 0 {
                    (s.width, s.height)
                } else {
                    (1280, 720)
                }
            };

            let (textures, wgpu_textures) =
                create_triple_buffers(&d3d11_device, &d3d12_device, &wgpu_device, init_size)
                    .expect("create_triple_buffers failed");

            let mut d3d11_params = MpvD3d11InitParams {
                device: d3d11_device.as_raw(),
            };
            let mut render_params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_API_TYPE,
                    data: c"d3d11".as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_D3D11_INIT_PARAMS,
                    data: (&mut d3d11_params as *mut MpvD3d11InitParams).cast(),
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];

            // render context はコアごとに 1 つまで。Teardown で前のものを free してから、ここで作る。
            let mut render_ctx: *mut MpvRenderContext = std::ptr::null_mut();
            let rc = unsafe {
                (api.mpv_render_context_create)(
                    &mut render_ctx,
                    mpv_send.get(),
                    render_params.as_mut_ptr(),
                )
            };
            assert_eq!(rc, 0, "mpv_render_context_create (d3d11) failed: {rc}");

            let signal = Arc::new(RenderSignal::new(
                init_size.0,
                init_size.1,
                fps_stats.clone(),
            ));
            unsafe {
                (api.mpv_render_context_set_update_callback)(
                    render_ctx,
                    Some(on_mpv_render_update),
                    Arc::as_ptr(&signal).cast_mut().cast(),
                );
            }

            let slots = Arc::new(Mutex::new(SlotState {
                generation: 1,
                textures: wgpu_textures,
                read_release: [0; 3],
                displayed: None,
                pending: None,
            }));

            UI_STATE.set(Some(UiState {
                app: app_weak.clone(),
                slots: slots.clone(),
                queue: d3d12_queue,
                frame_fence: frame_fence12,
                read_fence: read_fence12,
                read_value: 0,
                images: None,
                stats: fps_stats.clone(),
            }));

            let render_args = RenderThreadArgs {
                api: api.clone(),
                render_ctx: SendPtr(render_ctx),
                signal: signal.clone(),
                slots,
                d3d11_device,
                d3d11_context,
                frame_fence: frame_fence11,
                read_fence: read_fence11,
                d3d12_device,
                wgpu_device,
                textures,
                size: init_size,
            };
            let render_thread = std::thread::spawn(move || run_render_thread(render_args));

            // 再生開始は render context ができてから（できていないと VO の初期化が失敗する。render.h）。
            // 初回だけ読み込む。
            if !initial_load_done {
                initial_load_done = true;
                let load_args = [
                    c"loadfile".as_ptr(),
                    video_path_cstr.as_ptr(),
                    std::ptr::null(),
                ];
                unsafe {
                    (api.mpv_command)(mpv_send.get(), load_args.as_ptr());
                }
            }

            *pipeline_notifier.borrow_mut() = Some(RenderPipeline {
                api: api.clone(),
                render_ctx: SendPtr(render_ctx),
                signal,
                render_thread: Some(render_thread),
            });
        }
        RenderingState::BeforeRendering => {
            if let (Some(app), Some(p)) =
                (app_weak.upgrade(), pipeline_notifier.borrow().as_ref())
            {
                fps_stats.before.fetch_add(1, Ordering::Relaxed);
                fps_stats.e.report();
                fps_stats.f.report();
                fps_stats.a.set();
                fps_stats.f.set();
                let sz = app.window().size();
                // p.signal.notify_swap();
                p.signal.notify_resize(sz.width, sz.height);
                // p.signal.notify_resize(1920, 1080);
            }
        }
        RenderingState::AfterRendering => {
            // mpv に「1フレーム表示した」ことを伝える背圧。
            // 一度でも report_swap を呼ぶと、mpv は毎回呼ばれることを前提にする（render.h）。
            // そのため、ここでは条件を付けずに毎回通知する。
            if let Some(pipeline) = pipeline_notifier.borrow().as_ref() {
                fps_stats.after.fetch_add(1, Ordering::Relaxed);
                pipeline.signal.notify_swap();
            }
        }
        RenderingState::RenderingTeardown => {
            // 【既知の制限：デバイス再作成後に映像が戻らない。未対応（保留）】
            // v0.42.0 での調査結果：
            // - VO が使用中のまま mpv_render_context_free を呼ぶと kill_video_async → do_kill が走る。
            //   do_kill は error_playing = MPV_ERROR_VO_INIT_FAILED を設定し、error_on_track を呼ぶ。
            // - error_on_track の「代わりのトラックを選ぶ」分岐は track->dec_failed が条件なので通らず、
            //   映像トラックの選択が必ず外れる。音声トラックも映像トラックも選ばれていなければ
            //   stop_play = PT_ERROR となり、再生が終了する（keep-open はエラーによる停止には効かない）。
            // - 結果：音声ありのファイルは音声だけで再生が続き、新しい render context を作っても映像は戻らない。
            //   音声なしのファイル（静止画、無音の動画）は再生が終了する。
            //
            // 将来の対応方針：free の前に UI スレッドから vid を保存し、vid=no を同期的に設定する。
            // - vid=no は mp_switch_track_n(track = NULL) になり、uninit_video_chain で VO が通常の手順で
            //   終了する。error_playing も stop_play も触らない。free の時点で in_use が下りているので
            //   do_kill は走らない。
            // - Setup で新しい render context を作った後、保存した vid を書き戻すと reinit_video_chain が走り、
            //   新しい context で VO が作り直される。音声ありのファイルではこれで正しく復旧できることを確認済み。
            // - UI スレッドはレンダースレッドではないので、同期的な通常の API を呼んでも render.h の制約に反しない。
            // 保留の理由（再開時に確認すること）：
            // 1. 音声なしのファイルで vid=no にした後、再生ループ（playloop.c の handle_eof まわり、
            //    uninit_video_chain が設定する video_status）がすぐ終端とみなすかが未確認。
            //    終端とみなす場合、keep-open で一時停止した後に vid を戻して続きから再生できるかも不明。
            // 2. Slint が実際に Teardown → Setup を行う場面があるか不明。フルスクリーン切り替えでは起きない
            //    （起きていたら映像トラックが外れて映像が消えていたはず）。デバイスロスト時の動作は未確認。
            //    起きないなら、この対応自体が不要。
            // 3. プロパティ経由で vid を戻すと「ユーザーが明示的に選んだ」印が付く（FLAG_MARK_SELECTION）。
            //    プレイリストに対応する場合、次のファイルの自動選択に影響しうる。
            pipeline_notifier.borrow_mut().take();
            UI_STATE.set(None);
            // 旧デバイスのテクスチャを参照する Image を残すと、新しいデバイスで描画されてしまう
            if let Some(app) = app_weak.upgrade() {
                app.set_video_frame(Image::default());
            }
        }
        _ => {}
    })?;

    let result = app.run();

    // FPSレポーターを停止してから、render context → mpv の順で破棄する。
    fps_stop.store(true, Ordering::Release);
    let _ = fps_reporter.join();

    pipeline.borrow_mut().take();
    UI_STATE.set(None);
    drop(mpv_core);

    result?;
    Ok(())
}

// ============================================================================
// 採用しなかった提案とその理由（再検討を避けるための記録）
// ============================================================================
// - UI 側の D3D12 Signal / Wait の失敗を検出して作り直す：
//   失敗するのは Slint 自身のデバイスが失われたときだけで、こちらでは作り直せない。回復は Slint の
//   Teardown → Setup に任せる。D3D11 側の待ちは GPU 上の待ちなので、CPU はハングしない。
// - サイズ 0 のリサイズを除外する：Slint がサイズ 0 を通知しないので不要（AppWindow の上のコメント）。
// - リサイズ失敗を UI に通知する：有効なサイズでの作成が失敗するのはメモリ不足かデバイスロストだけで、
//   回復できない。panic のメッセージが標準エラーに出れば原因は分かる。
// - デバイスロスト時に CPU 側から D3D12 フェンスを Signal して、D3D11 の待ちを解く：
//   デバイスが失われた状態で動く根拠がない。D3D12 だけが失われ D3D11 が生きている場合に、
//   mpv_render_context_render / free が CPU 側でもブロックするかは未確認。
// - CPU でフェンスを待つ方式は、レンダースレッドがフレームごとに止まるうえ、デバイスロスト時は
//   INFINITE の待ちが Teardown の join ごと UI を固めるので、GPU 上で待つ方式を採用。
