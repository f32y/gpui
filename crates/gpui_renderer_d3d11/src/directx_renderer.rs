mod damage;
#[cfg(test)]
mod partial_tests;

use std::{
    ops::Range,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use gpui::{
    AtlasTextureId, BackdropBlur, Bounds, ContentMask, Corners, DevicePixels, GpuSpecs,
    MonochromeSprite, PaintSurface, PaintedPath, PathCurve, PathPaint, PathTile, PlatformAtlas,
    PolychromeSprite, PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow, Size, SubpixelSprite,
    Underline, WindowBackgroundAppearance, frame_stats, point, quad_depth, quad_depth_scale, size,
};
use gpui_util::ResultExt;
#[cfg(any(test, feature = "test-support", feature = "bench-support"))]
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
};
#[cfg(debug_assertions)]
use windows::Win32::Graphics::Direct3D11::{D3D11_RLDO_DETAIL, ID3D11Debug};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, RECT, S_OK},
        Graphics::{
            Direct2D::Common::D2D_RECT_F,
            Direct3D::{D3D_PRIMITIVE_TOPOLOGY, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP},
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET,
                D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_DEST_ALPHA,
                D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_INV_SRC1_COLOR, D3D11_BLEND_ONE,
                D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_SRC1_COLOR,
                D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_CLEAR_DEPTH,
                D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COLOR_WRITE_ENABLE_ALPHA,
                D3D11_COMPARISON_ALWAYS, D3D11_COMPARISON_GREATER, D3D11_CPU_ACCESS_WRITE,
                D3D11_CULL_NONE, D3D11_DEFAULT_STENCIL_READ_MASK, D3D11_DEFAULT_STENCIL_WRITE_MASK,
                D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_STENCILOP_DESC, D3D11_DEPTH_WRITE_MASK,
                D3D11_DEPTH_WRITE_MASK_ALL, D3D11_DEPTH_WRITE_MASK_ZERO,
                D3D11_FEATURE_D3D11_OPTIONS, D3D11_FEATURE_DATA_D3D11_OPTIONS, D3D11_FILL_SOLID,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAP_WRITE_DISCARD,
                D3D11_RASTERIZER_DESC, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, D3D11_SAMPLER_DESC,
                D3D11_STENCIL_OP_KEEP, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState,
                ID3D11Buffer, ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device,
                ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11PixelShader,
                ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
                ID3DUserDefinedAnnotation,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D32_FLOAT,
                    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
                },
                DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_PRESENT, DXGI_PRESENT_PARAMETERS,
                DXGI_SCALING_NONE, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1,
                IDXGIDevice, IDXGIFactory6, IDXGISwapChain1, IDXGISwapChain2,
            },
        },
        System::Threading::WaitForSingleObject,
    },
    core::{HSTRING, Interface},
};

use crate::FontRenderingParams;
use crate::directx_atlas::DirectXAtlas;
use crate::directx_devices::{DirectXDevices, try_to_recover_from_device_lost};
use crate::directx_renderer::damage::{FrameDamage, SceneDamage, select_primitives};
use crate::directx_renderer::shader_resources::{ShaderModule, ShaderStage, shader_bytes};
use crate::host_backdrop::{HostBackdropComposition, windows_build_number};

const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;
/// The backdrop is reduced before it is blurred. A Gaussian is scale invariant,
/// so shrinking the image and shrinking the kernel by the same factor gives the
/// same result for a sixteenth of the samples, and the difference the reduction
/// costs is detail that a blur destroys anyway.
const BACKDROP_BLUR_DOWNSCALE: u32 = 4;
/// Variance of the box filter the reduction applies, `(n^2 - 1) / 12` for an
/// `n`-wide box. Subtracting it from the requested variance keeps a small radius
/// from coming out wider than asked.
const BACKDROP_BLUR_DOWNSCALE_VARIANCE: f32 =
    ((BACKDROP_BLUR_DOWNSCALE * BACKDROP_BLUR_DOWNSCALE) as f32 - 1.0) / 12.0;
/// Averaging gamma-encoded colors darkens them, so the reduced copies hold
/// decoded values and need more range and precision than 8-bit unorm.
const BACKDROP_BLUR_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;
/// Swapchain flags: the frame-latency waitable object bounds the present
/// queue to `SetMaximumFrameLatency` frames. Must be passed identically to
/// creation and `ResizeBuffers`.
const SWAP_CHAIN_FLAGS: u32 = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
/// Upper bound on the pre-render latency wait; normally the handle is already
/// signaled (frame pacing comes from the vsync thread), the timeout only
/// keeps a compositor stall from freezing the UI thread.
const FRAME_LATENCY_WAIT_MS: u32 = 16;

/// Where a renderer's frames go.
#[derive(Clone, Copy)]
enum RenderTargetKind {
    /// A swap chain presented to a window, through DirectComposition unless
    /// `disable_direct_composition` is set.
    Window {
        hwnd: HWND,
        disable_direct_composition: bool,
    },
    /// A texture that is read back or discarded, never presented.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    Offscreen,
}

impl RenderTargetKind {
    fn uses_direct_composition(&self) -> bool {
        matches!(
            self,
            RenderTargetKind::Window {
                disable_direct_composition: false,
                ..
            }
        )
    }
}

/// Renders GPUI scenes into a window using Direct3D 11.
pub struct D3D11Renderer {
    target: RenderTargetKind,
    atlas: Arc<DirectXAtlas>,
    devices: Option<DirectXRendererDevices>,
    resources: Option<DirectXResources>,
    globals: DirectXGlobalElements,
    pipelines: DirectXRenderPipelines,
    target_alpha_enabled: bool,
    shows_native_views: bool,
    /// Remembered so a composition rebuilt after device loss matches the
    /// material the window is configured for.
    background_appearance: WindowBackgroundAppearance,
    composited_blur_available: bool,
    force_full_present: bool,
    /// Also empty while the composition is being rebuilt after device loss.
    composition: Option<WindowComposition>,
    /// Incremented whenever `composition` is replaced so the platform window
    /// knows to recreate native view visuals on the new DirectComposition device.
    composition_generation: u64,
    font_rendering_params: FontRenderingParams,
    invalidate_devices: Arc<AtomicBool>,
    damage: SceneDamage,
    partial_scene: Scene,
    atlas_reuse_version: u64,

    width: u32,
    height: u32,

    /// Whether we want to skip drwaing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,
}

/// Direct3D objects
#[derive(Clone)]
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    device_context1: Option<ID3D11DeviceContext1>,
    supports_clear_view: bool,
    rasterizer_state: ID3D11RasterizerState,
    scissor_rasterizer_state: ID3D11RasterizerState,
    dxgi_device: Option<IDXGIDevice>,
    annotation: Option<ID3DUserDefinedAnnotation>,
}

struct DirectXResources {
    // Direct3D rendering objects
    /// `None` for offscreen renderers, which draw into a plain texture.
    swap_chain: Option<IDXGISwapChain1>,
    /// Flags the swapchain was created with (needed again at `ResizeBuffers`).
    swap_chain_flags: u32,
    /// Frame-latency waitable handle (owned; closed on drop). `None` when the
    /// swapchain could not be created with the waitable flag or for offscreen targets.
    frame_latency_waitable: Option<isize>,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,
    /// Built on first use: most windows never paint a blurred region, and the
    /// intermediates are sized to the window.
    backdrop_blur: Option<BackdropBlurTargets>,
    depth_stencil_texture: ID3D11Texture2D,
    depth_stencil_view: Option<ID3D11DepthStencilView>,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    quad_pipeline: PipelineState<Quad>,
    opaque_quad_pipeline: OpaqueQuadPipeline,
    path_tile_pipeline: PipelineState<PathTile>,
    path_curves: StructuredBuffer<PathCurve>,
    path_paints: StructuredBuffer<PathPaint>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
    native_view_pipeline: PipelineState<NativeViewBounds>,
    backdrop_downsample_pipeline: PipelineState<BackdropBlurPass>,
    backdrop_blur_pipeline: PipelineState<BackdropBlurPass>,
    backdrop_composite_pipeline: PipelineState<BackdropBlurSprite>,
}

struct DirectXGlobalElements {
    global_params_buffer: Option<ID3D11Buffer>,
    batch_params_buffer: Option<ID3D11Buffer>,
    sampler: Option<ID3D11SamplerState>,
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

/// Placement of a native view's DirectComposition container visual for one frame.
pub struct NativeViewVisualPlacement<'a> {
    pub visual: &'a IDCompositionVisual,
    pub bounds: Bounds<DevicePixels>,
    pub clip_bounds: Bounds<DevicePixels>,
    pub visible: bool,
}

struct AttachedNativeVisual {
    visual: IDCompositionVisual,
    offset_x: f32,
    offset_y: f32,
    clip_rect: [f32; 4],
}

pub(crate) struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    root_visual: IDCompositionVisual,
    native_views_visual: IDCompositionVisual,
    swap_chain_visual: IDCompositionVisual,
    attached_native_visuals: Vec<AttachedNativeVisual>,
}

/// How the window's swap chain reaches the screen.
///
/// [`Self::Direct`] is plain DirectComposition, with native view visuals seated
/// beneath the GPUI swap chain visual so alpha cutouts reveal them while GPUI
/// overlays composite cleanly on top. [`Self::HostBackdrop`] additionally
/// carries a blurred backdrop beneath the swap chain, for windows that need the
/// material while they are not active (see [`crate::HostBackdropComposition`]).
pub(crate) enum WindowComposition {
    Direct(DirectComposition),
    HostBackdrop(#[expect(dead_code)] HostBackdropComposition),
}

impl DirectXRendererDevices {
    pub(crate) fn new(
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
            ..
        } = directx_devices;
        let dxgi_device = if disable_direct_composition {
            None
        } else {
            Some(device.cast().context("Creating DXGI device")?)
        };
        let annotation = device_context.cast().ok();
        let device_context1: Option<ID3D11DeviceContext1> = device_context.cast().ok();
        let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
        // SAFETY: The output points to the initialized options structure and
        // its size matches the selected feature query.
        let supports_clear_view = device_context1.is_some()
            && unsafe {
                device.CheckFeatureSupport(
                    D3D11_FEATURE_D3D11_OPTIONS,
                    &mut options as *mut _ as _,
                    std::mem::size_of_val(&options) as u32,
                )
            }
            .is_ok()
            && options.ClearView.as_bool();
        let rasterizer_state = create_rasterizer_state(device, false)?;
        let scissor_rasterizer_state = create_rasterizer_state(device, true)?;
        // SAFETY: The state was created on the same device as this context.
        unsafe { device_context.RSSetState(&rasterizer_state) };

        Ok(Self {
            adapter: adapter.clone(),
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            device_context1,
            supports_clear_view,
            rasterizer_state,
            scissor_rasterizer_state,
            dxgi_device,
            annotation,
        })
    }
}

impl D3D11Renderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition is disabled.");
        }
        Self::with_target(
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition,
            },
            directx_devices,
            font_rendering_params,
            invalidate_devices,
        )
    }

    /// Creates a renderer that draws into an offscreen texture instead of a window.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    pub(crate) fn new_offscreen(
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
    ) -> Result<Self> {
        Self::with_target(
            RenderTargetKind::Offscreen,
            directx_devices,
            font_rendering_params,
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn with_target(
        target: RenderTargetKind,
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        let devices =
            DirectXRendererDevices::new(directx_devices, !target.uses_direct_composition())
                .context("Creating DirectX devices")?;
        let atlas = Arc::new(DirectXAtlas::new(&devices.device, &devices.device_context));

        let resources =
            DirectXResources::new(&devices, 1, 1, target).context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let target_alpha_enabled = false;
        let pipelines = DirectXRenderPipelines::new(&devices.device, target_alpha_enabled)
            .context("Creating DirectX render pipelines")?;
        // The window's appearance arrives later through
        // `set_background_appearance`, which swaps the composition if it asks
        // for a material this one cannot draw.
        let background_appearance = WindowBackgroundAppearance::Opaque;
        let (composition, background_appearance) =
            create_window_composition(&devices, &resources, target, background_appearance)?;

        Ok(Self {
            target,
            atlas,
            devices: Some(devices),
            resources: Some(resources),
            globals,
            pipelines,
            target_alpha_enabled,
            shows_native_views: false,
            background_appearance,
            composited_blur_available: target.uses_direct_composition()
                && windows_build_number() >= 22000,
            force_full_present: false,
            composition,
            composition_generation: 1,
            font_rendering_params,
            invalidate_devices,
            damage: SceneDamage::new(BUFFER_COUNT),
            partial_scene: Scene::default(),
            atlas_reuse_version: 0,
            width: 1,
            height: 1,
            skip_draws: false,
        })
    }

    /// Returns the atlas used to store sprites for this renderer.
    pub fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    #[cfg(feature = "bench-support")]
    pub(crate) fn device_context(&self) -> &ID3D11DeviceContext {
        &self
            .devices
            .as_ref()
            .expect("offscreen renderers keep their devices")
            .device_context
    }

    /// Submits recorded commands to the GPU without waiting for them.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    pub(crate) fn flush(&self) {
        if let Some(devices) = &self.devices {
            unsafe { devices.device_context.Flush() };
        }
    }

    /// Fails if the device was removed, which offscreen renderers don't recover from.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    pub(crate) fn check_device(&self) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device.GetDeviceRemovedReason() }
            .context("DirectX device was lost during headless rendering")
    }

    #[cfg(test)]
    pub(crate) fn render_target(&self) -> Option<ID3D11Texture2D> {
        self.resources.as_ref()?.render_target.clone()
    }

    fn pre_draw(
        &self,
        clear_color: &[f32; 4],
        depth_scale: f32,
        region: Option<RECT>,
    ) -> Result<()> {
        let resources = self.resources.as_ref().expect("resources missing");
        let devices = self.devices.as_ref().context("devices missing")?;
        let device_context = &devices.device_context;
        let FontRenderingParams {
            gamma_ratios,
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
            is_bgr,
        } = self.font_rendering_params;
        update_buffer(
            device_context,
            self.globals.global_params_buffer.as_ref().unwrap(),
            &[GlobalParams {
                gamma_ratios,
                viewport_size: [resources.viewport.Width, resources.viewport.Height],
                grayscale_enhanced_contrast,
                subpixel_enhanced_contrast,
                is_bgr: is_bgr as u32,
                depth_scale,
                _pad: [0; 2],
            }],
        )?;
        let view = resources
            .render_target_view
            .as_ref()
            .context("missing render target view")?;
        // SAFETY: The view and states use this context's device. The optional
        // rectangle was clamped to the render target and is nonempty.
        unsafe {
            if let Some(region) = region {
                devices
                    .device_context1
                    .as_ref()
                    .context("partial clears unavailable")?
                    .ClearView(view, clear_color, Some(slice::from_ref(&region)));
                device_context.RSSetState(&devices.scissor_rasterizer_state);
                device_context.RSSetScissorRects(Some(slice::from_ref(&region)));
            } else {
                device_context.ClearRenderTargetView(view, clear_color);
                device_context.RSSetState(&devices.rasterizer_state);
            }
            device_context.ClearDepthStencilView(
                resources
                    .depth_stencil_view
                    .as_ref()
                    .context("missing depth stencil view")?,
                D3D11_CLEAR_DEPTH.0,
                0.0,
                0,
            );
            device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            device_context
                .VSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
            device_context
                .VSSetConstantBuffers(1, Some(slice::from_ref(&self.globals.batch_params_buffer)));
            device_context
                .PSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
        }
        Ok(())
    }

    fn discard_depth_buffer(&self) -> Option<()> {
        let context1 = self.devices.as_ref()?.device_context1.as_ref()?;
        let depth_stencil_view = self.resources.as_ref()?.depth_stencil_view.as_ref()?;
        unsafe { context1.DiscardView(depth_stencil_view) };
        Some(())
    }

    #[inline]
    fn present(&mut self, damage: Option<RECT>) -> Result<()> {
        let dirty_rects = damage.as_slice();
        let params = DXGI_PRESENT_PARAMETERS {
            DirtyRectsCount: dirty_rects.len() as u32,
            pDirtyRects: if dirty_rects.is_empty() {
                std::ptr::null_mut()
            } else {
                dirty_rects.as_ptr() as *mut RECT
            },
            pScrollRect: std::ptr::null_mut(),
            pScrollOffset: std::ptr::null_mut(),
        };
        let swap_chain = self
            .resources
            .as_ref()
            .context("resources missing")?
            .swap_chain
            .as_ref()
            .context("offscreen renderers have no swap chain to present")?;
        let result = unsafe { swap_chain.Present1(0, DXGI_PRESENT(0), &params) };
        // An occluded presentation may not rotate buffers. Reinitialize them
        // before using damage history after presentation resumes.
        if result != S_OK {
            self.damage.invalidate();
        }
        result.ok().context("Presenting swap chain failed")
    }

    /// Convert a logical-scaled damage rect to a back-buffer `RECT`, clamped
    /// to the swapchain extent. Returns `None` for empty/off-buffer rects.
    fn clamp_damage_rect(&self, rect: &Bounds<ScaledPixels>) -> Option<RECT> {
        let left = (rect.origin.x.0.floor() as i32).clamp(0, self.width as i32);
        let top = (rect.origin.y.0.floor() as i32).clamp(0, self.height as i32);
        let right =
            ((rect.origin.x.0 + rect.size.width.0).ceil() as i32).clamp(0, self.width as i32);
        let bottom =
            ((rect.origin.y.0 + rect.size.height.0).ceil() as i32).clamp(0, self.height as i32);
        (right > left && bottom > top).then_some(RECT {
            left,
            top,
            right,
            bottom,
        })
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        try_to_recover_from_device_lost(|| {
            self.handle_device_lost_impl(directx_devices)
                .context("D3D11Renderer handling device lost")
        })
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        let target = self.target;

        unsafe {
            #[cfg(debug_assertions)]
            if let Some(devices) = &self.devices {
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.resources.take();
            if let Some(devices) = &self.devices {
                devices.device_context.OMSetRenderTargets(None, None);
                devices.device_context.ClearState();
                devices.device_context.Flush();
                #[cfg(debug_assertions)]
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.composition.take();
            self.devices.take();
        }

        let devices =
            DirectXRendererDevices::new(directx_devices, !target.uses_direct_composition())
                .context("Recreating DirectX devices")?;
        let resources = DirectXResources::new(&devices, self.width, self.height, target)
            .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectXGlobalElements")?;
        let (composition, background_appearance) =
            create_window_composition(&devices, &resources, target, self.background_appearance)?;
        let target_alpha_enabled =
            target_alpha_enabled_for(background_appearance) || self.shows_native_views;
        let pipelines = DirectXRenderPipelines::new(&devices.device, target_alpha_enabled)
            .context("Creating DirectXRenderPipelines")?;

        self.atlas
            .handle_device_lost(&devices.device, &devices.device_context);

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }
        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = pipelines;
        self.composition = composition;
        self.composition_generation = self.composition_generation.wrapping_add(1);
        if self.background_appearance == WindowBackgroundAppearance::CompositedBlur
            && background_appearance == WindowBackgroundAppearance::Opaque
        {
            self.composited_blur_available = false;
        }
        self.background_appearance = background_appearance;
        self.target_alpha_enabled = target_alpha_enabled;
        self.force_full_present = true;
        self.damage.invalidate();
        self.skip_draws = true;
        Ok(())
    }

    pub fn set_background_appearance(
        &mut self,
        mut background_appearance: WindowBackgroundAppearance,
    ) -> Result<WindowBackgroundAppearance> {
        if background_appearance == WindowBackgroundAppearance::CompositedBlur
            && !self.composited_blur_available
        {
            background_appearance = WindowBackgroundAppearance::Opaque;
        }
        let applied = self.rebuild_composition(background_appearance)?;
        if background_appearance == WindowBackgroundAppearance::CompositedBlur
            && applied == WindowBackgroundAppearance::Opaque
        {
            self.composited_blur_available = false;
        }

        let target_alpha_enabled = target_alpha_enabled_for(applied) || self.shows_native_views;
        if target_alpha_enabled != self.target_alpha_enabled {
            let devices = self.devices.as_ref().context("DirectX devices missing")?;
            // Background appearance changes only on user input, so a one-time
            // pipeline rebuild is simpler than retaining duplicate states.
            self.pipelines = DirectXRenderPipelines::new(&devices.device, target_alpha_enabled)
                .context("Recreating DirectX render pipelines for window transparency")?;
            self.target_alpha_enabled = target_alpha_enabled;
        }
        self.background_appearance = applied;
        self.force_full_present = true;
        Ok(applied)
    }

    fn set_shows_native_views(&mut self, shows_native_views: bool) -> Result<()> {
        if shows_native_views == self.shows_native_views {
            return Ok(());
        }
        self.shows_native_views = shows_native_views;
        let target_alpha_enabled =
            target_alpha_enabled_for(self.background_appearance) || self.shows_native_views;
        if target_alpha_enabled != self.target_alpha_enabled {
            let devices = self.devices.as_ref().context("DirectX devices missing")?;
            self.pipelines = DirectXRenderPipelines::new(&devices.device, target_alpha_enabled)
                .context("Recreating DirectX render pipelines for native views")?;
            self.target_alpha_enabled = target_alpha_enabled;
            self.force_full_present = true;
        }
        Ok(())
    }

    /// Returns whether this renderer owns a DirectComposition tree capable of
    /// hosting native view visuals beneath the GPUI swap chain.
    pub fn supports_native_views(&self) -> bool {
        matches!(self.composition, Some(WindowComposition::Direct(_)))
    }

    /// Returns a generation counter incremented whenever the DirectComposition
    /// device and visual tree are recreated.
    pub fn composition_generation(&self) -> u64 {
        self.composition_generation
    }

    /// Creates a new container visual on the window's DirectComposition device
    /// for hosting a native view's visual tree.
    pub fn create_native_view_visual(&self) -> Result<IDCompositionVisual> {
        let Some(WindowComposition::Direct(composition)) = &self.composition else {
            anyhow::bail!("DirectComposition is unavailable for native view hosting");
        };
        composition.create_native_view_visual()
    }

    /// Detaches a native view container visual from the window's composition tree.
    pub fn remove_native_view_visual(&mut self, visual: &IDCompositionVisual) -> Result<()> {
        if let Some(WindowComposition::Direct(composition)) = &mut self.composition {
            composition.remove_native_view_visual(visual)?;
        }
        Ok(())
    }

    /// Synchronizes the z-order, position, clip rect, and visibility of native
    /// view container visuals beneath the GPUI swap chain.
    pub fn sync_native_view_visuals(
        &mut self,
        placements: &[NativeViewVisualPlacement<'_>],
    ) -> Result<()> {
        if let Some(WindowComposition::Direct(composition)) = &mut self.composition {
            composition.sync_native_view_visuals(placements)?;
        }
        Ok(())
    }

    pub fn background_appearance(&self) -> WindowBackgroundAppearance {
        self.background_appearance
    }

    pub fn composited_blur_available(&self) -> bool {
        self.composited_blur_available
    }

    /// Swap the composition when the appearance crosses between a DWM-drawn
    /// backdrop and one composed in the window's own tree. Both build a
    /// composition target for the same `HWND` and only one can own it, so the old
    /// tree is dropped before the new one is built.
    fn rebuild_composition(
        &mut self,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<WindowBackgroundAppearance> {
        let RenderTargetKind::Window {
            hwnd,
            disable_direct_composition: false,
        } = self.target
        else {
            return Ok(background_appearance);
        };
        if self.composition.as_ref().is_some_and(|composition| {
            composition.is_host_backdrop() == host_backdrop_wanted(background_appearance)
        }) {
            return Ok(background_appearance);
        }

        // Cloned so the borrow of `self` ends before the composition is replaced;
        // both are reference-counted interfaces, not copies of any resource.
        let devices = self.devices.as_ref().context("DirectX devices missing")?;
        let dxgi_device = devices
            .dxgi_device
            .as_ref()
            .context("DXGI device missing")?
            .clone();
        let swap_chain = self
            .resources
            .as_ref()
            .context("DirectX resources missing")?
            .swap_chain
            .as_ref()
            .context("swap chain missing")?
            .clone();

        self.composition = None;
        let (composition, applied) =
            WindowComposition::new(&dxgi_device, hwnd, background_appearance, &swap_chain)?;
        self.composition = Some(composition);
        self.composition_generation = self.composition_generation.wrapping_add(1);
        self.force_full_present = true;

        Ok(applied)
    }

    /// Renders and presents a scene unless drawing is paused after device recovery.
    pub fn draw(&mut self, scene: &Scene) -> Result<()> {
        if self.skip_draws {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            return Ok(());
        }
        self.set_shows_native_views(!scene.native_views.is_empty())?;
        debug_assert_eq!(
            self.target_alpha_enabled,
            target_alpha_enabled_for(self.background_appearance) || self.shows_native_views
        );
        // Bound the present queue without blocking indefinitely on a stalled compositor.
        if let Some(waitable) = self
            .resources
            .as_ref()
            .and_then(|resources| resources.frame_latency_waitable)
        {
            let timer = frame_stats::start_timer();
            unsafe {
                WaitForSingleObject(HANDLE(waitable as _), FRAME_LATENCY_WAIT_MS);
            }
            if let Some(start) = timer {
                frame_stats::record_gpu_wait(start.elapsed());
            }
        }
        let result = self
            .render_frame(scene)
            .and_then(|region| self.present(region));
        if let Err(error) = result {
            self.damage.invalidate();
            return Err(error);
        }
        self.force_full_present = false;
        Ok(())
    }

    fn render_frame(&mut self, scene: &Scene) -> Result<Option<RECT>> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let atlas_reuse_version = self.atlas.reuse_version();
        if self.force_full_present
            || !devices.supports_clear_view
            || self.atlas_reuse_version != atlas_reuse_version
        {
            self.damage.invalidate();
        }
        self.atlas_reuse_version = atlas_reuse_version;
        let viewport = Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(
                ScaledPixels(self.width as f32),
                ScaledPixels(self.height as f32),
            ),
        };
        let clear = clear_color(self.background_appearance);
        match self.damage.update(scene, None, viewport) {
            FrameDamage::Full => {
                self.render_region(scene, clear, None)?;
                Ok(None)
            }
            FrameDamage::Region(bounds) => {
                let region = self
                    .clamp_damage_rect(&bounds)
                    .context("empty partial draw region")?;
                let mut partial_scene = std::mem::take(&mut self.partial_scene);
                select_primitives(scene, bounds, &mut partial_scene);
                let result = self.render_region(&partial_scene, clear, Some(region));
                self.partial_scene = partial_scene;
                // SAFETY: Restore the shared context before glyph rasterization,
                // whose render targets have different dimensions and no scissor.
                let devices = self.devices.as_ref().context("devices missing")?;
                unsafe { devices.device_context.RSSetState(&devices.rasterizer_state) };
                result?;
                Ok(Some(region))
            }
            FrameDamage::None => Ok(None),
        }
    }

    /// Clear the render target to `clear_color` and encode every
    /// primitive batch of `scene` into it, without presenting. Shared by
    /// [`draw`](Self::draw) (which then presents) and
    /// [`render_to_image`](Self::render_to_image) (which reads the target back
    /// instead), so the two cannot drift.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    pub(crate) fn render(&mut self, scene: &Scene, clear_color: [f32; 4]) -> Result<()> {
        self.render_region(scene, clear_color, None)
    }

    fn render_region(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        region: Option<RECT>,
    ) -> Result<()> {
        let depth_scale = quad_depth_scale(scene.quads.len());
        self.pre_draw(&clear_color, depth_scale, region)?;
        self.upload_scene_buffers(scene)?;

        let annotation = self
            .devices
            .as_ref()
            .and_then(|devices| devices.annotation.clone())
            .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });

        let mut quad_cursor: u32 = 0;
        let mut path_tile_cursor = 0;
        if scene.backdrop_blurs.is_empty() {
            if !scene.quads.is_empty() {
                let _annotation = annotation.as_ref().map(|annotation| {
                    Annotation::new(
                        annotation,
                        HSTRING::from(format!("opaque quads ({})", scene.quads.len())),
                    )
                });
                self.draw_opaque_quads(0..scene.quads.len())?;
            }
            for batch in scene.batches() {
                self.draw_batch(
                    scene,
                    &batch,
                    depth_scale,
                    &mut quad_cursor,
                    &mut path_tile_cursor,
                    annotation.as_ref(),
                )?;
            }
        } else {
            // Backdrop blurs read what has been painted up to their draw order.
            // Run the opaque-quad pre-pass separately for each segment between
            // blur batches so later opaque quads do not appear in an earlier
            // blur snapshot.
            let batches: Vec<PrimitiveBatch> = scene.batches().collect();
            let mut cursor = 0;
            while cursor < batches.len() {
                let segment_end = batches[cursor..]
                    .iter()
                    .position(|batch| matches!(batch, PrimitiveBatch::BackdropBlurs(_)))
                    .map_or(batches.len(), |offset| cursor + offset);
                let segment = &batches[cursor..segment_end];
                if let Some(quad_range) = segment_quad_range(segment) {
                    let _annotation = annotation.as_ref().map(|annotation| {
                        Annotation::new(
                            annotation,
                            HSTRING::from(format!("opaque quads ({})", quad_range.len())),
                        )
                    });
                    self.set_viewport_depth_range(0.0, 1.0)?;
                    self.draw_opaque_quads(quad_range)?;
                }
                for batch in segment {
                    self.draw_batch(
                        scene,
                        batch,
                        depth_scale,
                        &mut quad_cursor,
                        &mut path_tile_cursor,
                        annotation.as_ref(),
                    )?;
                }
                if let Some(PrimitiveBatch::BackdropBlurs(range)) = batches.get(segment_end) {
                    let _annotation = annotation.as_ref().map(|annotation| {
                        Annotation::new(
                            annotation,
                            HSTRING::from(format!("backdrop blurs ({})", range.len())),
                        )
                    });
                    self.draw_backdrop_blurs(&scene.backdrop_blurs[range.clone()])?;
                    cursor = segment_end + 1;
                } else {
                    break;
                }
            }
        }
        self.discard_depth_buffer();
        Ok(())
    }

    fn draw_batch(
        &mut self,
        scene: &Scene,
        batch: &PrimitiveBatch,
        depth_scale: f32,
        quad_cursor: &mut u32,
        path_tile_cursor: &mut usize,
        annotation: Option<&ID3DUserDefinedAnnotation>,
    ) -> Result<()> {
        let _annotation =
            annotation.map(|annotation| Annotation::new(annotation, HSTRING::from(batch.label())));

        // Quad shaders assign each quad its own depth.
        // In every other batch type, the depth is fixed to the position of the quad cursor.
        if matches!(batch, PrimitiveBatch::Quads(_)) {
            self.set_viewport_depth_range(0.0, 1.0)?;
        } else {
            let depth = quad_depth(*quad_cursor, depth_scale);
            self.set_viewport_depth_range(depth, depth)?;
        }

        match batch {
            PrimitiveBatch::Shadows(range) => self.draw_shadows(range.start, range.len()),
            PrimitiveBatch::BackdropBlurs(range) => {
                self.draw_backdrop_blurs(&scene.backdrop_blurs[range.clone()])
            }
            PrimitiveBatch::Quads(range) => {
                *quad_cursor += range.len() as u32;
                self.draw_quads(range.start, range.len())
            }
            PrimitiveBatch::Paths(range) => {
                let tiles_start = *path_tile_cursor;
                *path_tile_cursor += scene.paths[range.clone()]
                    .iter()
                    .map(PaintedPath::tile_count)
                    .sum::<usize>();
                self.draw_paths(tiles_start..*path_tile_cursor)
            }
            PrimitiveBatch::Underlines(range) => self.draw_underlines(range.start, range.len()),
            PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                self.draw_monochrome_sprites(*texture_id, range.start, range.len())
            }
            PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                self.draw_subpixel_sprites(*texture_id, range.start, range.len())
            }
            PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                self.draw_polychrome_sprites(*texture_id, range.start, range.len())
            }
            PrimitiveBatch::Surfaces(range) => self.draw_surfaces(&scene.surfaces[range.clone()]),
            PrimitiveBatch::NativeViews(range) => self.draw_native_views(range.start, range.len()),
        }
        .with_context(|| {
            format!(
                "scene too large:\
                {} paths, {} shadows, {} quads, {} underlines, {} mono, {} subpixel, {} poly, {} surfaces",
                scene.paths.len(),
                scene.shadows.len(),
                scene.quads.len(),
                scene.underlines.len(),
                scene.monochrome_sprites.len(),
                scene.subpixel_sprites.len(),
                scene.polychrome_sprites.len(),
                scene.surfaces.len(),
            )
        })
    }

    /// Render `scene` to an offscreen CPU image **without presenting** so
    /// the window need never be shown or visible (the macOS headless path
    /// goes through MetalRenderer; this is the Windows analogue). Draws into
    /// the existing render target, copies it into a `D3D11_USAGE_STAGING`
    /// texture, maps it, and converts BGRA to RGBA.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        // A pending device-lost recovery (`skip_draws`) leaves the atlas holding
        // tile references from the previous device; drawing before the forced
        // re-render rebuilds them panics in `DirectXAtlasTextures::texture`.
        anyhow::ensure!(
            !self.skip_draws,
            "render_to_image unavailable while recovering from a lost device"
        );
        self.set_background_appearance(background_appearance)?;
        self.set_shows_native_views(!scene.native_views.is_empty())?;
        self.damage.invalidate();
        self.render(scene, clear_color(self.background_appearance))?;
        self.read_render_target()
    }

    /// Copies the render target into a CPU-readable texture and returns it as RGBA.
    #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
    pub(crate) fn read_render_target(&self) -> Result<image::RgbaImage> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let device = &devices.device;
        let context = &devices.device_context;
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("render target missing")?;

        // A CPU-readable copy of the render target.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut desc) };
        let width = desc.Width;
        let height = desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
        let staging = staging.context("creating staging texture")?;
        unsafe { context.CopyResource(&staging, render_target) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row_bytes = (width as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        // SAFETY: `Map` succeeded, so `pData` points at `RowPitch * height`
        // readable bytes for as long as the mapping is held, and `RowPitch >=
        // row_bytes` (it only ever adds trailing padding). `pixels` is sized
        // `row_bytes * height`, so every copy stays in bounds on both sides,
        // and the regions cannot overlap (`pixels` is a fresh allocation).
        unsafe {
            let src = mapped.pData as *const u8;
            for row in 0..height as usize {
                let s = src.add(row * mapped.RowPitch as usize);
                let d = pixels.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(s, d, row_bytes);
            }
            context.Unmap(&staging, 0);
        }
        // The render target is BGRA; image::RgbaImage expects RGBA.
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .context("Failed to build RgbaImage from staging readback")
    }

    fn set_viewport_depth_range(&self, minimum_depth: f32, maximum_depth: f32) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        // Equal endpoints collapse every shader depth to the same value.
        let viewport = D3D11_VIEWPORT {
            MinDepth: minimum_depth,
            MaxDepth: maximum_depth,
            ..resources.viewport
        };
        unsafe {
            devices
                .device_context
                .RSSetViewports(Some(slice::from_ref(&viewport)))
        };
        Ok(())
    }

    fn draw_opaque_quads(&self, quad_range: Range<usize>) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.opaque_quad_pipeline.draw_range(
            &devices.device_context,
            &self.pipelines.quad_pipeline,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            quad_range,
        )
    }

    /// Returns whether this renderer has flagged the shared graphics session for recovery.
    pub fn has_pending_invalidation(&self) -> bool {
        self.invalidate_devices.load(Ordering::Acquire)
    }

    /// Resizes the render target, requesting device recovery if the resize fails.
    pub fn resize(&mut self, new_size: Size<DevicePixels>) {
        if let Err(error) = self.try_resize(new_size) {
            log::error!("Failed to resize renderer, invalidating devices: {error}");
            // The vsync thread must recreate the devices because the window lost its render target.
            self.invalidate_devices.store(true, Ordering::Release);
        }
    }

    pub(crate) fn try_resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        let width = new_size.width.0.max(1) as u32;
        let height = new_size.height.0.max(1) as u32;
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.damage.invalidate();

        // Clear the render target before resizing
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        let resources = self.resources.as_mut().context("resources missing")?;
        resources.render_target.take();
        resources.render_target_view.take();

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // But here we just return the error, because we are handling device lost scenarios elsewhere.
        if let Some(swap_chain) = &resources.swap_chain {
            unsafe {
                swap_chain
                    .ResizeBuffers(
                        BUFFER_COUNT as u32,
                        width,
                        height,
                        RENDER_TARGET_FORMAT,
                        // Must match the creation flags or the call fails.
                        DXGI_SWAP_CHAIN_FLAG(resources.swap_chain_flags as i32),
                    )
                    .context("Failed to resize swap chain")?;
            }
        }

        resources.recreate_resources(devices, width, height)?;

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }

        Ok(())
    }

    fn upload_scene_buffers(&mut self, scene: &Scene) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;

        if !scene.shadows.is_empty() {
            self.pipelines.shadow_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.shadows,
            )?;
        }

        if !scene.quads.is_empty() {
            self.pipelines.quad_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.quads,
            )?;
        }

        if !scene.paths.is_empty() {
            let mut paints = Vec::with_capacity(scene.paths.len());
            let mut curves = Vec::new();
            let mut tiles = Vec::new();
            for path in &scene.paths {
                path.append_to(&mut paints, &mut curves, &mut tiles);
            }

            self.pipelines.path_tile_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &tiles,
            )?;
            self.pipelines
                .path_curves
                .write(&devices.device, &devices.device_context, &curves)?;
            self.pipelines
                .path_paints
                .write(&devices.device, &devices.device_context, &paints)?;
            let buffers = [
                self.pipelines.path_curves.view.clone(),
                self.pipelines.path_paints.view.clone(),
            ];
            unsafe {
                devices
                    .device_context
                    .VSSetShaderResources(2, Some(&buffers));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&buffers));
            }
        }

        if !scene.underlines.is_empty() {
            self.pipelines.underline_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.underlines,
            )?;
        }

        if !scene.monochrome_sprites.is_empty() {
            self.pipelines.mono_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.monochrome_sprites,
            )?;
        }

        if !scene.subpixel_sprites.is_empty() {
            self.pipelines.subpixel_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.subpixel_sprites,
            )?;
        }

        if !scene.polychrome_sprites.is_empty() {
            self.pipelines.poly_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.polychrome_sprites,
            )?;
        }

        if !scene.native_views.is_empty() {
            let native_view_bounds: Vec<NativeViewBounds> = scene
                .native_views
                .iter()
                .map(|native_view| NativeViewBounds {
                    bounds: native_view.bounds,
                    content_mask: native_view.content_mask,
                })
                .collect();
            self.pipelines.native_view_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &native_view_bounds,
            )?;
        }

        Ok(())
    }

    fn draw_shadows(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.shadow_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_quads(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.quad_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_paths(&mut self, tile_range: Range<usize>) -> Result<()> {
        if tile_range.is_empty() {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.path_tile_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            tile_range.start as u32,
            tile_range.len() as u32,
        )
    }

    /// Replace each region's backdrop with a blurred copy of itself: take a
    /// snapshot of what the frame has painted so far, reduce it, run the two
    /// separable Gaussian passes over the reduction, then upsample it back into
    /// the region's rounded shape.
    ///
    /// Every blur in the batch reads the same snapshot, so overlapping regions of
    /// one batch cannot smear each other.
    fn draw_backdrop_blurs(&mut self, blurs: &[BackdropBlur]) -> Result<()> {
        if blurs.is_empty()
            || !blurs.iter().any(|blur| {
                blur.opacity > 0.0 && !blur.bounds.intersect(&blur.content_mask.bounds).is_empty()
            })
        {
            return Ok(());
        }
        self.prepare_backdrop_blur_targets()?;

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let targets = resources
            .backdrop_blur
            .as_ref()
            .context("backdrop blur targets missing")?;
        let batch_params_buffer = self
            .globals
            .batch_params_buffer
            .as_ref()
            .context("batch params buffer missing")?;
        let context = &devices.device_context;
        let render_target = resources
            .render_target
            .as_ref()
            .context("missing render target")?;
        let reduced_bounds = Bounds {
            origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size: size(ScaledPixels(targets.size[0]), ScaledPixels(targets.size[1])),
        };
        let scale = BACKDROP_BLUR_DOWNSCALE as f32;

        unsafe { context.CopyResource(&targets.source, render_target) };

        for blur in blurs {
            if blur.opacity <= 0.0 || blur.bounds.intersect(&blur.content_mask.bounds).is_empty() {
                continue;
            }
            // The reduction already low-passed the image; asking the kernel for
            // the full requested width on top of it would over-blur.
            let sigma = (blur.sigma.0 * blur.sigma.0 - BACKDROP_BLUR_DOWNSCALE_VARIANCE)
                .max(0.0)
                .sqrt()
                / scale;
            // The reduction reads only the region itself, edge-replicating it
            // outward: the surrounding frame sits on other surfaces whose
            // premultiplied color would darken the region's rim. Every later
            // pass then covers the whole reduced image rather than the region
            // plus its kernel margin, because at a sixteenth of the pixels the
            // saving is a fraction of a millisecond and the reduction has
            // already replaced everything outside the region with its edge.
            let region_min = [
                blur.bounds.origin.x.0.clamp(0.5, self.width as f32 - 0.5),
                blur.bounds.origin.y.0.clamp(0.5, self.height as f32 - 0.5),
            ];
            let region_max = [
                (blur.bounds.origin.x.0 + blur.bounds.size.width.0)
                    .clamp(region_min[0], self.width as f32 - 0.5),
                (blur.bounds.origin.y.0 + blur.bounds.size.height.0)
                    .clamp(region_min[1], self.height as f32 - 0.5),
            ];
            let reduced_max = [targets.size[0] - 0.5, targets.size[1] - 0.5];
            let pass = |direction, sigma, source_size, source_scale, source_min, source_max| {
                BackdropBlurPass {
                    bounds: reduced_bounds,
                    target_size: targets.size,
                    source_size,
                    direction,
                    sigma,
                    source_scale,
                    source_min,
                    source_max,
                }
            };
            let passes = [
                // Reduction: no kernel, four taps per output pixel.
                pass(
                    [0.0, 0.0],
                    0.0,
                    [self.width as f32, self.height as f32],
                    scale,
                    region_min,
                    region_max,
                ),
                pass(
                    [1.0, 0.0],
                    sigma,
                    targets.size,
                    1.0,
                    [0.5, 0.5],
                    reduced_max,
                ),
                pass(
                    [0.0, 1.0],
                    sigma,
                    targets.size,
                    1.0,
                    [0.5, 0.5],
                    reduced_max,
                ),
            ];

            unsafe {
                context.RSSetViewports(Some(slice::from_ref(&targets.viewport)));
            }
            for (index, pass_params) in passes.into_iter().enumerate() {
                let pipeline = if index == 0 {
                    &mut self.pipelines.backdrop_downsample_pipeline
                } else {
                    &mut self.pipelines.backdrop_blur_pipeline
                };
                pipeline.update_buffer(&devices.device, context, &[pass_params])?;
                let source = if index == 0 {
                    &targets.source_view
                } else {
                    &targets.scratch_view[(index - 1) % 2]
                };
                unsafe {
                    context.OMSetRenderTargets(
                        Some(slice::from_ref(&targets.scratch_target[index % 2])),
                        None,
                    );
                }
                pipeline.draw_range_with_texture(
                    context,
                    slice::from_ref(source),
                    batch_params_buffer,
                    slice::from_ref(&self.globals.sampler),
                    0,
                    1,
                )?;
            }

            unsafe {
                context
                    .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
                context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            }
            self.pipelines.backdrop_composite_pipeline.update_buffer(
                &devices.device,
                context,
                &[BackdropBlurSprite {
                    bounds: blur.bounds,
                    content_mask: blur.content_mask,
                    corner_radii: blur.corner_radii,
                    source_size: targets.size,
                    source_scale: scale,
                    opacity: blur.opacity,
                }],
            )?;
            self.pipelines
                .backdrop_composite_pipeline
                .draw_range_with_texture(
                    context,
                    slice::from_ref(&targets.scratch_view[(passes.len() - 1) % 2]),
                    batch_params_buffer,
                    slice::from_ref(&self.globals.sampler),
                    0,
                    1,
                )?;
        }

        unsafe {
            context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
        }
        Ok(())
    }

    fn prepare_backdrop_blur_targets(&mut self) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let device = devices.device.clone();
        let (width, height) = (self.width, self.height);
        let resources = self.resources.as_mut().context("resources missing")?;
        if resources.backdrop_blur.is_none() {
            resources.backdrop_blur = Some(
                BackdropBlurTargets::new(&device, width, height)
                    .context("Creating backdrop blur intermediate textures")?,
            );
        }
        Ok(())
    }

    fn draw_underlines(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.underline_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_monochrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.mono_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_subpixel_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.subpixel_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_polychrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.poly_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        Ok(())
    }

    fn draw_native_views(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.native_view_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            start as u32,
            len as u32,
        )
    }

    /// Returns the specifications of the GPU used by this renderer.
    pub fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let is_software_emulated = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("Unknown Vendor (ID: {:#X})", id),
        };
        let driver_version = unsafe { devices.adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .map(|version| {
                format!(
                    "{}.{}.{}.{}",
                    version >> 48,
                    (version >> 32) & 0xFFFF,
                    (version >> 16) & 0xFFFF,
                    version & 0xFFFF
                )
            })
            .context("Failed to get gpu driver info")
            .log_err()
            .unwrap_or("Unknown Driver".to_string());
        Ok(GpuSpecs {
            is_software_emulated,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    /// Resumes drawing after the scene has been rebuilt with the recovered device.
    pub fn mark_drawable(&mut self) {
        self.skip_draws = false;
    }
}

impl DirectXResources {
    fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        target: RenderTargetKind,
    ) -> Result<Self> {
        let (swap_chain, swap_chain_flags, frame_latency_waitable) = match target {
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition,
            } => {
                // Prefer a waitable swapchain (present queue bounded to one frame);
                // fall back to a plain one if the flag is rejected.
                let (swap_chain, swap_chain_flags) = match create_swap_chain_with_flags(
                    devices,
                    hwnd,
                    width,
                    height,
                    disable_direct_composition,
                    SWAP_CHAIN_FLAGS,
                ) {
                    Ok(swap_chain) => (swap_chain, SWAP_CHAIN_FLAGS),
                    Err(err) => {
                        log::warn!(
                            "Waitable swapchain unavailable, frame latency unbounded: {err:#}"
                        );
                        (
                            create_swap_chain_with_flags(
                                devices,
                                hwnd,
                                width,
                                height,
                                disable_direct_composition,
                                0,
                            )?,
                            0,
                        )
                    }
                };
                let frame_latency_waitable = if swap_chain_flags == SWAP_CHAIN_FLAGS {
                    setup_frame_latency_waitable(&swap_chain)
                        .context("Configuring frame latency waitable")
                        .log_err()
                } else {
                    None
                };
                (Some(swap_chain), swap_chain_flags, frame_latency_waitable)
            }
            #[cfg(any(test, feature = "test-support", feature = "bench-support"))]
            RenderTargetKind::Offscreen => (None, 0, None),
        };

        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, swap_chain.as_ref(), width, height)?;

        Ok(Self {
            swap_chain,
            swap_chain_flags,
            frame_latency_waitable,
            render_target: Some(render_target),
            render_target_view,
            backdrop_blur: None,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        })
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, self.swap_chain.as_ref(), width, height)?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        // Sized to the old window; the next blurred frame rebuilds them.
        self.backdrop_blur = None;
        self.depth_stencil_texture = depth_stencil_texture;
        self.depth_stencil_view = depth_stencil_view;
        self.viewport = viewport;
        Ok(())
    }
}

impl Drop for DirectXResources {
    fn drop(&mut self) {
        if let Some(handle) = self.frame_latency_waitable.take() {
            unsafe {
                let _ = CloseHandle(HANDLE(handle as _));
            }
        }
    }
}

impl DirectXRenderPipelines {
    pub fn new(device: &ID3D11Device, target_alpha_enabled: bool) -> Result<Self> {
        let shadow_pipeline = PipelineState::new(
            device,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let quad_pipeline = PipelineState::new(
            device,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let path_tile_pipeline = PipelineState::new(
            device,
            "path_tile_pipeline",
            ShaderModule::PathTile,
            64,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let path_curves = StructuredBuffer::new(device, "path_curves", 256)?;
        let path_paints = StructuredBuffer::new(device, "path_paints", 64)?;
        let underline_pipeline = PipelineState::new(
            device,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let mono_sprites = PipelineState::new(
            device,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            create_blend_state_for_subpixel_rendering(device)?,
        )?;
        let poly_sprites = PipelineState::new(
            device,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            create_blend_state(device, target_alpha_enabled)?,
        )?;
        let native_view_pipeline = PipelineState::new(
            device,
            "native_view_pipeline",
            ShaderModule::NativeView,
            4,
            create_blend_state_for_native_view_cutout(device)?,
        )?;
        let backdrop_downsample_pipeline = PipelineState::new(
            device,
            "backdrop_downsample_pipeline",
            ShaderModule::BackdropDownsample,
            1,
            create_blend_state_for_backdrop_pass(device)?,
        )?;
        let backdrop_blur_pipeline = PipelineState::new(
            device,
            "backdrop_blur_pipeline",
            ShaderModule::BackdropBlur,
            1,
            create_blend_state_for_backdrop_pass(device)?,
        )?;
        let backdrop_composite_pipeline = PipelineState::new(
            device,
            "backdrop_composite_pipeline",
            ShaderModule::BackdropComposite,
            1,
            create_blend_state_for_backdrop_composite(device, target_alpha_enabled)?,
        )?;
        let opaque_quad_pipeline = OpaqueQuadPipeline::new(device, target_alpha_enabled)?;

        Ok(Self {
            shadow_pipeline,
            quad_pipeline,
            opaque_quad_pipeline,
            path_tile_pipeline,
            path_curves,
            path_paints,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
            native_view_pipeline,
            backdrop_downsample_pipeline,
            backdrop_blur_pipeline,
            backdrop_composite_pipeline,
        })
    }
}

impl WindowComposition {
    /// Build the composition `background_appearance` calls for and point it at
    /// `swap_chain`.
    pub fn new(
        dxgi_device: &IDXGIDevice,
        hwnd: HWND,
        background_appearance: WindowBackgroundAppearance,
        swap_chain: &IDXGISwapChain1,
    ) -> Result<(Self, WindowBackgroundAppearance)> {
        let mut applied = background_appearance;
        if host_backdrop_wanted(background_appearance) {
            let host: Result<_> = (|| {
                #[cfg(test)]
                tests::check_backdrop_stage(tests::BackdropStage::Create)?;
                let composition = HostBackdropComposition::new(hwnd)
                    .context("Creating HostBackdropComposition")?;
                #[cfg(test)]
                tests::check_backdrop_stage(tests::BackdropStage::Attach)?;
                composition
                    .set_swap_chain(swap_chain)
                    .context("Setting swap chain for HostBackdropComposition")?;
                Ok(composition)
            })();
            match host {
                Ok(composition) => return Ok((Self::HostBackdrop(composition), applied)),
                Err(error) => {
                    log::warn!(
                        "Composited background unavailable; using an opaque surface: {error:#}"
                    );
                    applied = WindowBackgroundAppearance::Opaque;
                }
            }
        }

        let composition =
            DirectComposition::new(dxgi_device, hwnd).context("Creating DirectComposition")?;
        composition
            .set_swap_chain(swap_chain)
            .context("Setting swap chain for DirectComposition")?;
        Ok((Self::Direct(composition), applied))
    }

    fn is_host_backdrop(&self) -> bool {
        matches!(self, Self::HostBackdrop(_))
    }
}

/// Whether `background_appearance` needs its material composed in the window's
/// own tree instead of asked of DWM.
fn host_backdrop_wanted(background_appearance: WindowBackgroundAppearance) -> bool {
    matches!(
        background_appearance,
        WindowBackgroundAppearance::CompositedBlur
    )
}

impl DirectComposition {
    pub fn new(dxgi_device: &IDXGIDevice, hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device(dxgi_device)?;
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, false) }?;
        let root_visual = unsafe { comp_device.CreateVisual() }?;
        let native_views_visual = unsafe { comp_device.CreateVisual() }?;
        let swap_chain_visual = unsafe { comp_device.CreateVisual() }?;
        unsafe {
            root_visual.AddVisual(&native_views_visual, false, None)?;
            root_visual.AddVisual(&swap_chain_visual, true, &native_views_visual)?;
            comp_target.SetRoot(&root_visual)?;
        }

        Ok(Self {
            comp_device,
            comp_target,
            root_visual,
            native_views_visual,
            swap_chain_visual,
            attached_native_visuals: Vec::new(),
        })
    }

    pub fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.swap_chain_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self.root_visual)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }

    fn create_native_view_visual(&self) -> Result<IDCompositionVisual> {
        Ok(unsafe { self.comp_device.CreateVisual() }?)
    }

    fn remove_native_view_visual(&mut self, visual: &IDCompositionVisual) -> Result<()> {
        let target_raw = visual.as_raw();
        let before = self.attached_native_visuals.len();
        self.attached_native_visuals
            .retain(|attached| attached.visual.as_raw() != target_raw);
        if self.attached_native_visuals.len() != before {
            unsafe {
                let _ = self.native_views_visual.RemoveVisual(visual);
                self.comp_device.Commit()?;
            }
        }
        Ok(())
    }

    fn sync_native_view_visuals(
        &mut self,
        placements: &[NativeViewVisualPlacement<'_>],
    ) -> Result<()> {
        let visible_placements: Vec<&NativeViewVisualPlacement<'_>> = placements
            .iter()
            .filter(|placement| {
                placement.visible
                    && !placement.bounds.is_empty()
                    && !placement.clip_bounds.is_empty()
            })
            .collect();

        if visible_placements.is_empty() && self.attached_native_visuals.is_empty() {
            return Ok(());
        }

        let order_matches = visible_placements.len() == self.attached_native_visuals.len()
            && visible_placements
                .iter()
                .zip(self.attached_native_visuals.iter())
                .all(|(placement, attached)| placement.visual.as_raw() == attached.visual.as_raw());

        let mut needs_commit = false;

        if !order_matches {
            unsafe {
                self.native_views_visual.RemoveAllVisuals()?;
            }
            self.attached_native_visuals.clear();
            for placement in &visible_placements {
                let (offset_x, offset_y, clip_rect) = visual_geometry(placement);
                unsafe {
                    placement.visual.SetOffsetX2(offset_x)?;
                    placement.visual.SetOffsetY2(offset_y)?;
                    let clip = D2D_RECT_F {
                        left: clip_rect[0],
                        top: clip_rect[1],
                        right: clip_rect[2],
                        bottom: clip_rect[3],
                    };
                    placement.visual.SetClip2(&clip)?;
                    self.native_views_visual
                        .AddVisual(placement.visual, true, None)?;
                }
                self.attached_native_visuals.push(AttachedNativeVisual {
                    visual: placement.visual.clone(),
                    offset_x,
                    offset_y,
                    clip_rect,
                });
            }
            needs_commit = true;
        } else {
            for (placement, attached) in visible_placements
                .iter()
                .zip(self.attached_native_visuals.iter_mut())
            {
                let (offset_x, offset_y, clip_rect) = visual_geometry(placement);
                if attached.offset_x != offset_x {
                    unsafe { placement.visual.SetOffsetX2(offset_x)? };
                    attached.offset_x = offset_x;
                    needs_commit = true;
                }
                if attached.offset_y != offset_y {
                    unsafe { placement.visual.SetOffsetY2(offset_y)? };
                    attached.offset_y = offset_y;
                    needs_commit = true;
                }
                if attached.clip_rect != clip_rect {
                    let clip = D2D_RECT_F {
                        left: clip_rect[0],
                        top: clip_rect[1],
                        right: clip_rect[2],
                        bottom: clip_rect[3],
                    };
                    unsafe { placement.visual.SetClip2(&clip)? };
                    attached.clip_rect = clip_rect;
                    needs_commit = true;
                }
            }
        }

        if needs_commit {
            unsafe { self.comp_device.Commit()? };
        }
        Ok(())
    }
}

fn visual_geometry(placement: &NativeViewVisualPlacement<'_>) -> (f32, f32, [f32; 4]) {
    let offset_x = placement.bounds.origin.x.0 as f32;
    let offset_y = placement.bounds.origin.y.0 as f32;
    let clip_left = (placement.clip_bounds.origin.x.0 as f32 - offset_x).max(0.0);
    let clip_top = (placement.clip_bounds.origin.y.0 as f32 - offset_y).max(0.0);
    let clip_right = (placement.clip_bounds.right().0 as f32 - offset_x).max(clip_left);
    let clip_bottom = (placement.clip_bounds.bottom().0 as f32 - offset_y).max(clip_top);
    (
        offset_x,
        offset_y,
        [clip_left, clip_top, clip_right, clip_bottom],
    )
}

impl DirectXGlobalElements {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let global_params_buffer = create_constant_buffer::<GlobalParams>(device)?;
        let batch_params_buffer = create_constant_buffer::<BatchParams>(device)?;

        let sampler = unsafe {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            device.CreateSamplerState(&desc, Some(&mut output))?;
            output
        };

        Ok(Self {
            global_params_buffer,
            batch_params_buffer,
            sampler,
        })
    }
}

#[derive(Debug, Default)]
#[repr(C)]
struct GlobalParams {
    gamma_ratios: [f32; 4],
    viewport_size: [f32; 2],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    depth_scale: f32,
    _pad: [u32; 2],
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct BatchParams {
    start_index: u32,
    _padding: [u32; 3],
}

struct StructuredBuffer<T> {
    label: &'static str,
    buffer: ID3D11Buffer,
    capacity: usize,
    view: Option<ID3D11ShaderResourceView>,
    _marker: std::marker::PhantomData<T>,
}

impl<T> StructuredBuffer<T> {
    fn new(device: &ID3D11Device, label: &'static str, capacity: usize) -> Result<Self> {
        let buffer = create_buffer(device, std::mem::size_of::<T>(), capacity)?;
        let view = create_buffer_view(device, &buffer)?;
        Ok(StructuredBuffer {
            label,
            buffer,
            capacity,
            view,
            _marker: std::marker::PhantomData,
        })
    }

    fn write(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.ensure_capacity(device, data.len())?;
        update_buffer(device_context, &self.buffer, data)
    }

    fn ensure_capacity(&mut self, device: &ID3D11Device, len: usize) -> Result<()> {
        if self.capacity < len {
            let element_size = std::mem::size_of::<T>().max(1);
            let required_size = len.checked_mul(element_size);
            anyhow::ensure!(
                required_size.is_some_and(|size| size <= MAX_INSTANCE_BUFFER_SIZE),
                "{} buffer needs {len} elements of {element_size} bytes, above the maximum of {MAX_INSTANCE_BUFFER_SIZE} bytes",
                self.label
            );
            let new_capacity = len
                .next_power_of_two()
                .min(MAX_INSTANCE_BUFFER_SIZE / element_size);
            log::debug!(
                "Updating {} buffer size from {} to {}",
                self.label,
                self.capacity,
                new_capacity
            );
            let buffer = create_buffer(device, std::mem::size_of::<T>(), new_capacity)?;
            let view = create_buffer_view(device, &buffer)?;
            self.buffer = buffer;
            self.view = view;
            self.capacity = new_capacity;
        }
        Ok(())
    }
}

struct PipelineState<T> {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    instances: StructuredBuffer<T>,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_state: ID3D11BlendState,
    ) -> Result<Self> {
        let vertex =
            create_vertex_shader(device, shader_bytes(shader_module, ShaderStage::Vertex)?)?;
        let fragment =
            create_fragment_shader(device, shader_bytes(shader_module, ShaderStage::Fragment)?)?;

        Ok(PipelineState {
            vertex,
            fragment,
            instances: StructuredBuffer::new(device, label, buffer_size)?,
            blend_state,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ZERO)?,
        })
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.instances.write(device, device_context, data)
    }

    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        batch_params_buffer: &ID3D11Buffer,
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_range_with_texture(
        &self,
        device_context: &ID3D11DeviceContext,
        texture: &[Option<ID3D11ShaderResourceView>],
        batch_params_buffer: &ID3D11Buffer,
        sampler: &[Option<ID3D11SamplerState>],
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.PSSetSamplers(0, Some(sampler));
            device_context.VSSetShaderResources(0, Some(texture));
            device_context.PSSetShaderResources(0, Some(texture));
            device_context.DrawInstanced(4, instance_count, 0, 0);
            let unbound = [None];
            device_context.VSSetShaderResources(0, Some(&unbound));
            device_context.PSSetShaderResources(0, Some(&unbound));
        }
        Ok(())
    }

    fn ensure_range(&self, first_instance: u32, instance_count: u32) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.instances.capacity,
            "DirectX instance range exceeds the {} buffer",
            self.instances.label
        );
        Ok(())
    }
}

/// Draws opaque rectangles ahead of everything else, writing depth so that
/// later passes skip the pixels they cover.
struct OpaqueQuadPipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl OpaqueQuadPipeline {
    fn new(device: &ID3D11Device, target_alpha_enabled: bool) -> Result<Self> {
        let vertex = create_vertex_shader(
            device,
            shader_bytes(ShaderModule::OpaqueQuad, ShaderStage::Vertex)?,
        )?;
        let fragment = create_fragment_shader(
            device,
            shader_bytes(ShaderModule::OpaqueQuad, ShaderStage::Fragment)?,
        )?;
        Ok(OpaqueQuadPipeline {
            vertex,
            fragment,
            blend_state: create_opaque_blend_state(device, target_alpha_enabled)?,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ALL)?,
        })
    }

    /// Draws the quads in `quad_range`, last first. The vertex shader drops all
    /// but opaque rectangles.
    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        quad_pipeline: &PipelineState<Quad>,
        batch_params_buffer: &ID3D11Buffer,
        quad_range: Range<usize>,
    ) -> Result<()> {
        if quad_range.is_empty() {
            return Ok(());
        }
        quad_pipeline.ensure_range(quad_range.start as u32, quad_range.len() as u32)?;
        // Drawing front to back lets the depth test skip pixels that a later
        // quad already covers.
        update_batch_start(
            device_context,
            batch_params_buffer,
            (quad_range.end - 1) as u32,
        )?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&quad_pipeline.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe { device_context.DrawInstanced(4, quad_range.len() as u32, 0, 0) };
        Ok(())
    }
}

fn segment_quad_range(batches: &[PrimitiveBatch]) -> Option<Range<usize>> {
    let mut start = None;
    let mut end = 0;
    for batch in batches {
        if let PrimitiveBatch::Quads(range) = batch {
            if start.is_none() {
                start = Some(range.start);
            }
            end = range.end;
        }
    }
    start.map(|start| start..end)
}

/// Intermediates for [`D3D11Renderer::draw_backdrop_blurs`]. The swap chain
/// buffer cannot be bound as a shader resource, so the frame so far is copied
/// into `source` before anything samples it.
struct BackdropBlurTargets {
    source: ID3D11Texture2D,
    source_view: Option<ID3D11ShaderResourceView>,
    /// Ping-pong pair at the reduced resolution. The views keep their textures
    /// alive, so the textures themselves are not held separately.
    scratch_target: [Option<ID3D11RenderTargetView>; 2],
    scratch_view: [Option<ID3D11ShaderResourceView>; 2],
    viewport: D3D11_VIEWPORT,
    /// Reduced resolution in pixels, as the shaders want it.
    size: [f32; 2],
}

impl BackdropBlurTargets {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let source = create_texture(
            device,
            width,
            height,
            RENDER_TARGET_FORMAT,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
        )?;
        let mut source_view = None;
        unsafe { device.CreateShaderResourceView(&source, None, Some(&mut source_view))? };

        // Round up so the reduction covers the last partial block of pixels.
        let reduced_width = width.div_ceil(BACKDROP_BLUR_DOWNSCALE).max(1);
        let reduced_height = height.div_ceil(BACKDROP_BLUR_DOWNSCALE).max(1);
        let mut scratch_target = [None, None];
        let mut scratch_view = [None, None];
        for index in 0..2 {
            let texture = create_texture(
                device,
                reduced_width,
                reduced_height,
                BACKDROP_BLUR_FORMAT,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )?;
            unsafe {
                device.CreateRenderTargetView(&texture, None, Some(&mut scratch_target[index]))?;
                device.CreateShaderResourceView(&texture, None, Some(&mut scratch_view[index]))?;
            }
        }

        Ok(Self {
            source,
            source_view,
            scratch_target,
            scratch_view,
            viewport: D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: reduced_width as f32,
                Height: reduced_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            },
            size: [reduced_width as f32, reduced_height as f32],
        })
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct BackdropBlurPass {
    bounds: Bounds<ScaledPixels>,
    target_size: [f32; 2],
    source_size: [f32; 2],
    direction: [f32; 2],
    sigma: f32,
    source_scale: f32,
    source_min: [f32; 2],
    source_max: [f32; 2],
}

#[derive(Clone, Copy)]
#[repr(C)]
struct NativeViewBounds {
    bounds: Bounds<ScaledPixels>,
    content_mask: ContentMask<ScaledPixels>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct BackdropBlurSprite {
    bounds: Bounds<ScaledPixels>,
    content_mask: ContentMask<ScaledPixels>,
    corner_radii: Corners<ScaledPixels>,
    source_size: [f32; 2],
    source_scale: f32,
    opacity: f32,
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

/// Attaches a window's composition swap chain to the window, if it uses DirectComposition.
fn create_window_composition(
    devices: &DirectXRendererDevices,
    resources: &DirectXResources,
    target: RenderTargetKind,
    background_appearance: WindowBackgroundAppearance,
) -> Result<(Option<WindowComposition>, WindowBackgroundAppearance)> {
    let RenderTargetKind::Window {
        hwnd,
        disable_direct_composition: false,
    } = target
    else {
        return Ok((None, background_appearance));
    };
    let dxgi_device = devices
        .dxgi_device
        .as_ref()
        .context("DirectComposition needs a DXGI device")?;
    let swap_chain = resources
        .swap_chain
        .as_ref()
        .context("DirectComposition needs a swap chain")?;
    let (composition, applied) =
        WindowComposition::new(dxgi_device, hwnd, background_appearance, swap_chain)?;
    Ok((Some(composition), applied))
}

/// The color a window's frame starts from before the scene is drawn.
fn clear_color(background_appearance: WindowBackgroundAppearance) -> [f32; 4] {
    match background_appearance {
        WindowBackgroundAppearance::Opaque => [1.0f32; 4],
        _ => [0.0f32; 4],
    }
}

#[inline]
fn get_comp_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(dxgi_device)? })
}

/// Create the swapchain for either presentation path with the given flags.
fn create_swap_chain_with_flags(
    devices: &DirectXRendererDevices,
    hwnd: HWND,
    width: u32,
    height: u32,
    disable_direct_composition: bool,
    flags: u32,
) -> Result<IDXGISwapChain1> {
    if disable_direct_composition {
        create_swap_chain(
            &devices.dxgi_factory,
            &devices.device,
            hwnd,
            width,
            height,
            flags,
        )
    } else {
        create_swap_chain_for_composition(
            &devices.dxgi_factory,
            &devices.device,
            width,
            height,
            flags,
        )
    }
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    flags: u32,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: flags,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

/// Configure the frame-latency waitable object on a swapchain created with
/// `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`, returning the raw
/// waitable handle (owned by the caller).
fn setup_frame_latency_waitable(swap_chain: &IDXGISwapChain1) -> Result<isize> {
    let swap_chain2: IDXGISwapChain2 = swap_chain.cast()?;
    unsafe {
        swap_chain2.SetMaximumFrameLatency(1)?;
        let handle = swap_chain2.GetFrameLatencyWaitableObject();
        anyhow::ensure!(!handle.is_invalid(), "null frame latency waitable handle");
        Ok(handle.0 as isize)
    }
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
    flags: u32,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: flags,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: Option<&IDXGISwapChain1>,
    width: u32,
    height: u32,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    ID3D11Texture2D,
    Option<ID3D11DepthStencilView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device, width, height)?;
    let (depth_stencil_texture, depth_stencil_view) =
        create_depth_stencil_texture_and_view(&devices.device, width, height)?;
    let viewport = set_viewport(&devices.device_context, width as f32, height as f32);
    Ok((
        render_target,
        render_target_view,
        depth_stencil_texture,
        depth_stencil_view,
        viewport,
    ))
}

#[inline]
fn create_render_target_and_its_view(
    swap_chain: Option<&IDXGISwapChain1>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = match swap_chain {
        Some(swap_chain) => unsafe { swap_chain.GetBuffer(0) }?,
        None => {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: RENDER_TARGET_FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            texture.context("creating offscreen render target")?
        }
    };
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

#[inline]
fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind_flags: u32,
) -> Result<ID3D11Texture2D> {
    unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.context("Creating texture returned nothing")
    }
}

#[inline]
fn set_viewport(device_context: &ID3D11DeviceContext, width: f32, height: f32) -> D3D11_VIEWPORT {
    let viewport = [D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }];
    unsafe { device_context.RSSetViewports(Some(&viewport)) };
    viewport[0]
}

#[inline]
fn create_depth_stencil_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11DepthStencilView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_D32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut view = None;
    unsafe { device.CreateDepthStencilView(&texture, None, Some(&mut view))? };
    Ok((texture, view))
}

#[inline]
fn create_rasterizer_state(
    device: &ID3D11Device,
    scissor_enabled: bool,
) -> Result<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        ScissorEnable: scissor_enabled.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    // SAFETY: The descriptor is fully initialized and the device owns the state.
    let rasterizer_state = unsafe {
        let mut state = None;
        device.CreateRasterizerState(&desc, Some(&mut state))?;
        state.unwrap()
    };
    Ok(rasterizer_state)
}

/// Opaque composition still needs RGB blending for antialiased edges and
/// translucent controls; suppressing only alpha writes keeps the back buffer
/// at the clear value of 1 without breaking those primitives.
fn render_target_write_mask(target_alpha_enabled: bool) -> u8 {
    let all = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    if target_alpha_enabled {
        all
    } else {
        all & !(D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8)
    }
}

fn target_alpha_enabled_for(background_appearance: WindowBackgroundAppearance) -> bool {
    !matches!(background_appearance, WindowBackgroundAppearance::Opaque)
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(
    device: &ID3D11Device,
    target_alpha_enabled: bool,
) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = render_target_write_mask(target_alpha_enabled);
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_opaque_blend_state(
    device: &ID3D11Device,
    target_alpha_enabled: bool,
) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask = render_target_write_mask(target_alpha_enabled);
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_depth_stencil_state(
    device: &ID3D11Device,
    write_mask: D3D11_DEPTH_WRITE_MASK,
) -> Result<ID3D11DepthStencilState> {
    let stencil_op = D3D11_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D11_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
        StencilPassOp: D3D11_STENCIL_OP_KEEP,
        StencilFunc: D3D11_COMPARISON_ALWAYS,
    };
    let desc = D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: true.into(),
        DepthWriteMask: write_mask,
        DepthFunc: D3D11_COMPARISON_GREATER,
        StencilEnable: false.into(),
        StencilReadMask: D3D11_DEFAULT_STENCIL_READ_MASK as u8,
        StencilWriteMask: D3D11_DEFAULT_STENCIL_WRITE_MASK as u8,
        FrontFace: stencil_op,
        BackFace: stencil_op,
    };
    unsafe {
        let mut state = None;
        device.CreateDepthStencilState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

/// Erases GPUI pixels beneath a native view cutout using Porter-Duff
/// destination-out so the DirectComposition visual behind the swap chain shows
/// through with antialiased rounded corners.
#[inline]
fn create_blend_state_for_native_view_cutout(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

/// The reduction and blur passes write their target outright; there is nothing
/// underneath them to blend with.
#[inline]
fn create_blend_state_for_backdrop_pass(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

/// The composite pass replaces color inside the blurred shape and leaves the
/// destination alpha untouched. Its pixels come from that same destination, so
/// how much of the desktop a transparent window covers has not changed, and
/// recomputing it from the coverage this pass writes would push the region
/// toward opaque.
///
/// The shader hands over color scaled by coverage alone, so the source factor
/// is the destination's alpha: the render target holds color premultiplied by
/// transparency, and the region has to be written back in that same form at the
/// transparency it already had. An opaque window clears its alpha to one, where
/// this factor is the identity.
#[inline]
fn create_blend_state_for_backdrop_composite(
    device: &ID3D11Device,
    target_alpha_enabled: bool,
) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_DEST_ALPHA;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].RenderTargetWriteMask = render_target_write_mask(target_alpha_enabled);
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_subpixel_rendering(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC1_COLOR;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC1_COLOR;
    // It does not make sense to draw transparent subpixel-rendered text, since it cannot be meaningfully alpha-blended onto anything else.
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask = render_target_write_mask(false);

    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_vertex_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_fragment_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer)
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    let byte_width = element_size
        .checked_mul(buffer_size)
        .and_then(|size| u32::try_from(size).ok())
        .context("structured buffer size overflows u32")?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: u32::try_from(element_size)
            .context("structured buffer stride overflows u32")?,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, None, Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    unsafe {
        let mut dest = std::mem::zeroed();
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
        device_context.Unmap(buffer, 0);
    }
    Ok(())
}

#[inline]
fn update_batch_start(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    first_instance: u32,
) -> Result<()> {
    update_buffer(
        device_context,
        buffer,
        &[BatchParams {
            start_index: first_instance,
            _padding: [0; 3],
        }],
    )
}

#[inline]
fn set_pipeline_state(
    device_context: &ID3D11DeviceContext,
    buffer_view: &[Option<ID3D11ShaderResourceView>],
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vertex_shader: &ID3D11VertexShader,
    fragment_shader: &ID3D11PixelShader,
    blend_state: &ID3D11BlendState,
    depth_stencil_state: &ID3D11DepthStencilState,
) {
    unsafe {
        device_context.VSSetShaderResources(1, Some(buffer_view));
        device_context.PSSetShaderResources(1, Some(buffer_view));
        device_context.IASetPrimitiveTopology(topology);
        device_context.VSSetShader(vertex_shader, None);
        device_context.PSSetShader(fragment_shader, None);
        device_context.OMSetBlendState(blend_state, None, 0xFFFFFFFF);
        device_context.OMSetDepthStencilState(depth_stencil_state, 0);
    }
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

const BUFFER_COUNT: usize = 3;

pub(crate) mod shader_resources {
    use anyhow::Result;

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        OpaqueQuad,
        Shadow,
        Underline,
        PathTile,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
        NativeView,
        BackdropDownsample,
        BackdropBlur,
        BackdropComposite,
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderStage {
        Vertex,
        Fragment,
    }

    macro_rules! compiled_shader {
        ($name:literal) => {
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso"))
        };
    }

    pub(crate) fn shader_bytes(module: ShaderModule, stage: ShaderStage) -> Result<&'static [u8]> {
        let bytes: &'static [u8] = match (module, stage) {
            (ShaderModule::Quad, ShaderStage::Vertex) => compiled_shader!("quad_vs"),
            (ShaderModule::Quad, ShaderStage::Fragment) => compiled_shader!("quad_ps"),
            (ShaderModule::OpaqueQuad, ShaderStage::Vertex) => compiled_shader!("opaque_quad_vs"),
            (ShaderModule::OpaqueQuad, ShaderStage::Fragment) => compiled_shader!("opaque_quad_ps"),
            (ShaderModule::Shadow, ShaderStage::Vertex) => compiled_shader!("shadow_vs"),
            (ShaderModule::Shadow, ShaderStage::Fragment) => compiled_shader!("shadow_ps"),
            (ShaderModule::Underline, ShaderStage::Vertex) => compiled_shader!("underline_vs"),
            (ShaderModule::Underline, ShaderStage::Fragment) => compiled_shader!("underline_ps"),
            (ShaderModule::PathTile, ShaderStage::Vertex) => compiled_shader!("path_tile_vs"),
            (ShaderModule::PathTile, ShaderStage::Fragment) => compiled_shader!("path_tile_ps"),
            (ShaderModule::MonochromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("monochrome_sprite_vs")
            }
            (ShaderModule::MonochromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("monochrome_sprite_ps")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Vertex) => {
                compiled_shader!("subpixel_sprite_vs")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Fragment) => {
                compiled_shader!("subpixel_sprite_ps")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("polychrome_sprite_vs")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("polychrome_sprite_ps")
            }
            (ShaderModule::NativeView, ShaderStage::Vertex) => compiled_shader!("native_view_vs"),
            (ShaderModule::NativeView, ShaderStage::Fragment) => {
                compiled_shader!("native_view_ps")
            }
            (ShaderModule::BackdropDownsample, ShaderStage::Vertex) => {
                compiled_shader!("backdrop_downsample_vs")
            }
            (ShaderModule::BackdropDownsample, ShaderStage::Fragment) => {
                compiled_shader!("backdrop_downsample_ps")
            }
            (ShaderModule::BackdropBlur, ShaderStage::Vertex) => {
                compiled_shader!("backdrop_blur_vs")
            }
            (ShaderModule::BackdropBlur, ShaderStage::Fragment) => {
                compiled_shader!("backdrop_blur_ps")
            }
            (ShaderModule::BackdropComposite, ShaderStage::Vertex) => {
                compiled_shader!("backdrop_composite_vs")
            }
            (ShaderModule::BackdropComposite, ShaderStage::Fragment) => {
                compiled_shader!("backdrop_composite_ps")
            }
        };
        // The build script emits empty placeholders when it cannot run fxc.exe.
        anyhow::ensure!(
            !bytes.is_empty(),
            "gpui_renderer_d3d11 was built without compiled shaders; see build.rs"
        );
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, atomic::AtomicBool};

    use crate::FontRenderingParams;
    use crate::directx_devices::DirectXDevices;
    use crate::directx_renderer::{
        D3D11Renderer, WindowComposition, render_target_write_mask, target_alpha_enabled_for,
    };
    use crate::host_backdrop::windows_build_number;
    use anyhow::Result;
    use gpui::{
        BackdropBlur, Bounds, ContentMask, DevicePixels, Quad, ScaledPixels, Scene,
        WindowBackgroundAppearance, black, point, red, size, white,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Direct3D11::D3D11_COLOR_WRITE_ENABLE_ALPHA;
    use windows::Win32::System::Ole::OleInitialize;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::w;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum BackdropStage {
        Create,
        Attach,
    }

    thread_local! {
        static BACKDROP_FAILURE: Cell<Option<BackdropStage>> = const { Cell::new(None) };
    }

    pub(super) fn check_backdrop_stage(stage: BackdropStage) -> Result<()> {
        BACKDROP_FAILURE.with(|failure| {
            if failure.get() == Some(stage) {
                failure.set(None);
                anyhow::bail!("injected backdrop initialization failure");
            }
            Ok(())
        })
    }

    pub(super) fn test_font_rendering_params() -> FontRenderingParams {
        FontRenderingParams {
            gamma_ratios: [0.0; 4],
            grayscale_enhanced_contrast: 1.0,
            subpixel_enhanced_contrast: 0.5,
            is_bgr: false,
        }
    }

    pub(super) fn new_test_renderer(hwnd: HWND, devices: &DirectXDevices) -> Result<D3D11Renderer> {
        D3D11Renderer::new(
            hwnd,
            devices,
            false,
            test_font_rendering_params(),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(super) struct TestWindow(pub(super) HWND);

    impl TestWindow {
        pub(super) fn new() -> Result<Self> {
            unsafe {
                OleInitialize(None)?;
                Ok(Self(CreateWindowExW(
                    WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("menu rendering test"),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )?))
            }
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0).unwrap() };
        }
    }

    fn assert_opaque_surface_draws(renderer: &mut D3D11Renderer) -> Result<()> {
        assert_eq!(
            renderer.background_appearance(),
            WindowBackgroundAppearance::Opaque
        );
        assert!(matches!(
            renderer.composition,
            Some(WindowComposition::Direct(_))
        ));
        assert!(!renderer.target_alpha_enabled);
        renderer.try_resize(size(DevicePixels(64), DevicePixels(64)))?;
        renderer.mark_drawable();
        renderer.draw(&Scene::default())
    }

    #[test]
    fn unavailable_backdrop_keeps_a_drawable_surface_after_reuse_and_recovery() -> Result<()> {
        let window = TestWindow::new()?;
        let devices = DirectXDevices::new(false)?;
        let mut renderer = new_test_renderer(window.0, &devices)?;
        renderer.composited_blur_available = false;
        for _ in 0..2 {
            assert_eq!(
                renderer.set_background_appearance(WindowBackgroundAppearance::CompositedBlur)?,
                WindowBackgroundAppearance::Opaque
            );
            assert_opaque_surface_draws(&mut renderer)?;
        }
        renderer.handle_device_lost_impl(&devices)?;
        assert_opaque_surface_draws(&mut renderer)
    }

    #[test]
    fn failed_backdrop_creation_or_attachment_restores_the_content_surface() -> Result<()> {
        for stage in [BackdropStage::Create, BackdropStage::Attach] {
            if stage == BackdropStage::Attach && windows_build_number() < 22000 {
                continue;
            }
            let window = TestWindow::new()?;
            let devices = DirectXDevices::new(false)?;
            let mut renderer = new_test_renderer(window.0, &devices)?;
            renderer.composited_blur_available = true;
            BACKDROP_FAILURE.with(|failure| failure.set(Some(stage)));
            assert_eq!(
                renderer.set_background_appearance(WindowBackgroundAppearance::CompositedBlur)?,
                WindowBackgroundAppearance::Opaque
            );
            BACKDROP_FAILURE.with(|failure| assert!(failure.get().is_none()));
            assert!(!renderer.composited_blur_available);
            assert_opaque_surface_draws(&mut renderer)?;
            assert_eq!(
                renderer.set_background_appearance(WindowBackgroundAppearance::CompositedBlur)?,
                WindowBackgroundAppearance::Opaque
            );

            // Recovery must make the same substitution if a previously usable
            // backdrop cannot be rebuilt with the replacement graphics device.
            renderer.background_appearance = WindowBackgroundAppearance::CompositedBlur;
            BACKDROP_FAILURE.with(|failure| failure.set(Some(stage)));
            renderer.handle_device_lost_impl(&devices)?;
            BACKDROP_FAILURE.with(|failure| assert!(failure.get().is_none()));
            assert_opaque_surface_draws(&mut renderer)?;
        }
        Ok(())
    }

    #[test]
    fn backdrop_blur_preserves_alpha_and_restores_the_viewport() -> Result<()> {
        let window = TestWindow::new()?;
        let devices = DirectXDevices::new(false)?;
        let mut renderer = new_test_renderer(window.0, &devices)?;
        renderer.try_resize(size(DevicePixels(64), DevicePixels(64)))?;
        let bounds = |x, y, width, height| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        };
        let content_mask = ContentMask::new(bounds(0., 0., 64., 64.));

        for alpha in [1., 0.5] {
            let mut scene = Scene::default();
            for (x, color) in [(0., black()), (32., white())] {
                scene.insert_primitive(Quad {
                    bounds: bounds(x, 0., 32., 64.),
                    content_mask,
                    background: color.opacity(alpha).into(),
                    ..Default::default()
                });
            }
            scene.insert_primitive(BackdropBlur {
                bounds: bounds(8., 8., 48., 48.),
                content_mask,
                sigma: ScaledPixels(4.),
                opacity: 1.,
                ..Default::default()
            });
            scene.insert_primitive(Quad {
                bounds: bounds(52., 54., 10., 8.),
                content_mask,
                background: red().into(),
                ..Default::default()
            });
            scene.finish();

            let image =
                renderer.render_to_image(&scene, WindowBackgroundAppearance::Transparent)?;
            let image_pixel = |x, y| {
                image.get_pixel_checked(x, y).ok_or_else(|| {
                    anyhow::anyhow!("pixel ({x}, {y}) is outside the rendered image")
                })
            };
            let before_blur = image_pixel(28, 4)?;
            let blurred = image_pixel(28, 32)?;
            let expected_alpha = (alpha * 255.).round() as u8;
            assert_eq!(before_blur.0[0], 0);
            assert!(blurred.0[0] > 10 && blurred.0[0] < expected_alpha);
            assert!(blurred.0[3].abs_diff(expected_alpha) <= 1);
            assert_eq!(image_pixel(58, 58)?.0, [255, 0, 0, 255]);
        }
        Ok(())
    }

    #[test]
    fn native_view_cutout_erases_background_and_allows_overlays() -> Result<()> {
        use gpui::{Corners, HitboxId, Hsla, NativeViewId, PaintNativeView, blue, rgb};

        let window = TestWindow::new()?;
        let devices = DirectXDevices::new(false)?;
        let mut renderer = new_test_renderer(window.0, &devices)?;
        renderer.try_resize(size(DevicePixels(64), DevicePixels(64)))?;

        let rect = |x, y, width, height| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        };
        let full_mask = ContentMask::new(rect(0., 0., 64., 64.));
        let rounded_mask = ContentMask {
            bounds: rect(8., 8., 48., 48.),
            corner_radii: Corners::all(ScaledPixels(12.)),
        };

        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            bounds: rect(0., 0., 64., 64.),
            content_mask: full_mask,
            background: blue().into(),
            ..Default::default()
        });
        scene.insert_primitive(PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id: HitboxId::placeholder(),
            bounds: rect(8., 8., 48., 48.),
            content_mask: rounded_mask,
            background: Default::default(),
        });
        scene.insert_primitive(Quad {
            bounds: rect(20., 20., 20., 20.),
            content_mask: full_mask,
            background: red().into(),
            ..Default::default()
        });
        scene.insert_primitive(Quad {
            bounds: rect(44., 24., 10., 10.),
            content_mask: full_mask,
            background: Hsla::from(rgb(0x00ff00)).opacity(0.5).into(),
            ..Default::default()
        });
        scene.finish();

        let image = renderer.render_to_image(&scene, WindowBackgroundAppearance::Opaque)?;
        assert!(renderer.target_alpha_enabled);

        // Background outside the native view remains opaque blue.
        assert_eq!(image.get_pixel(2, 2).0, [0, 0, 255, 255]);
        // Pixel inside the bounding rect but outside the 12px rounded corner stays opaque blue.
        assert_eq!(image.get_pixel(9, 9).0, [0, 0, 255, 255]);
        // Uncovered interior of the native view is erased to transparent black.
        assert_eq!(image.get_pixel(14, 32).0, [0, 0, 0, 0]);
        // Opaque GPUI overlay painted after the native view restores full alpha on top.
        assert_eq!(image.get_pixel(30, 30).0, [255, 0, 0, 255]);
        // Translucent GPUI overlay painted after the native view writes premultiplied alpha.
        let translucent = image.get_pixel(48, 28).0;
        assert_eq!(translucent[0], 0);
        assert!(translucent[1].abs_diff(128) <= 2);
        assert_eq!(translucent[2], 0);
        assert!(translucent[3].abs_diff(128) <= 2);

        // Returning to a scene without native views restores opaque alpha suppression.
        let empty_scene = Scene::default();
        let _ = renderer.render_to_image(&empty_scene, WindowBackgroundAppearance::Opaque)?;
        assert!(!renderer.target_alpha_enabled);
        Ok(())
    }

    #[test]
    fn opaque_target_write_mask_blocks_only_alpha() {
        let alpha = D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8;
        let opaque = render_target_write_mask(false);
        let transparent = render_target_write_mask(true);

        assert_eq!(opaque & alpha, 0);
        assert_ne!(transparent & alpha, 0);
        assert_eq!(opaque | alpha, transparent);
        assert!(!target_alpha_enabled_for(
            WindowBackgroundAppearance::Opaque
        ));
        assert!(target_alpha_enabled_for(
            WindowBackgroundAppearance::Blurred
        ));
    }
}
