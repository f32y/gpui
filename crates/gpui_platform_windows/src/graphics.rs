#[cfg(feature = "d3d11")]
pub(crate) use gpui_renderer_d3d11::{
    D3D11Renderer as GraphicsRenderer, D3D11Session as GraphicsSession, NativeViewVisualPlacement,
    system_blur_enabled,
};

#[cfg(not(feature = "d3d11"))]
pub(crate) use unavailable::{
    GraphicsRenderer, GraphicsSession, NativeViewVisualPlacement, system_blur_enabled,
};

#[cfg(not(feature = "d3d11"))]
mod unavailable {
    use std::sync::Arc;

    use anyhow::Result;
    use gpui::{
        Bounds, DevicePixels, GpuSpecs, PlatformAtlas, Scene, Size, WindowBackgroundAppearance,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;

    #[expect(dead_code)]
    pub(crate) struct NativeViewVisualPlacement<'a> {
        pub(crate) visual: &'a IDCompositionVisual,
        pub(crate) bounds: Bounds<DevicePixels>,
        pub(crate) clip_bounds: Bounds<DevicePixels>,
        pub(crate) visible: bool,
    }

    #[derive(Clone)]
    pub(crate) enum GraphicsSession {}

    impl GraphicsSession {
        pub(crate) fn new(
            _disable_direct_composition: bool,
            _prioritize_integrated_gpu: bool,
        ) -> Result<Self> {
            anyhow::bail!(crate::graphics::WINDOWING_REQUIRES_D3D11)
        }

        pub(crate) fn device_monitor(
            &self,
            _on_recovered: impl Fn(&Self) + Send + 'static,
        ) -> fn() -> Result<()> {
            match *self {}
        }

        pub(crate) fn uses_direct_composition(&self) -> bool {
            match *self {}
        }

        pub(crate) fn invalidation_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
            match *self {}
        }

        pub(crate) fn create_renderer(
            &self,
            _hwnd: HWND,
            _font_params: &crate::direct_write::FontRenderingParams,
        ) -> Result<GraphicsRenderer> {
            match *self {}
        }
    }

    pub(crate) fn system_blur_enabled() -> bool {
        false
    }

    pub(crate) enum GraphicsRenderer {}

    impl GraphicsRenderer {
        pub(crate) fn resize(&mut self, _size: Size<DevicePixels>) {
            match *self {}
        }

        pub(crate) fn has_pending_invalidation(&self) -> bool {
            match *self {}
        }

        pub(crate) fn mark_drawable(&mut self) {
            match *self {}
        }

        pub(crate) fn set_background_appearance(
            &mut self,
            _background_appearance: WindowBackgroundAppearance,
        ) -> Result<WindowBackgroundAppearance> {
            match *self {}
        }

        pub(crate) fn background_appearance(&self) -> WindowBackgroundAppearance {
            match *self {}
        }

        pub(crate) fn composited_blur_available(&self) -> bool {
            match *self {}
        }

        pub(crate) fn draw(&mut self, _scene: &Scene) -> Result<()> {
            match *self {}
        }

        #[cfg(feature = "test-support")]
        pub(crate) fn render_to_image(
            &mut self,
            _scene: &Scene,
            _background_appearance: WindowBackgroundAppearance,
        ) -> Result<image::RgbaImage> {
            match *self {}
        }

        pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            match *self {}
        }

        pub(crate) fn gpu_specs(&self) -> Result<GpuSpecs> {
            match *self {}
        }

        pub(crate) fn supports_native_views(&self) -> bool {
            match *self {}
        }

        pub(crate) fn composition_generation(&self) -> u64 {
            match *self {}
        }

        pub(crate) fn create_native_view_visual(&self) -> Result<IDCompositionVisual> {
            match *self {}
        }

        pub(crate) fn remove_native_view_visual(
            &mut self,
            _visual: &IDCompositionVisual,
        ) -> Result<()> {
            match *self {}
        }

        pub(crate) fn sync_native_view_visuals(
            &mut self,
            _placements: &[NativeViewVisualPlacement<'_>],
        ) -> Result<()> {
            match *self {}
        }
    }
}
pub(crate) const WINDOWING_REQUIRES_D3D11: &str = "Windows windowing requires the `d3d11` feature";
