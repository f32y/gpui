#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    any::Any,
    cell::RefCell,
    ffi::c_void,
    ptr::NonNull,
    rc::{Rc, Weak},
    sync::atomic::Ordering,
};

use gpui::{
    Bounds, DevicePixels, KeyDownEvent, MouseButton, NativeViewId, Pixels, PlatformInput, Point,
    Scene, point, size,
};
use gpui_util::ResultExt;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        Graphics::DirectComposition::IDCompositionVisual,
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            WindowsAndMessaging::{
                GetForegroundWindow, HCURSOR, IsChild, SetCursor, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
                WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
                WM_XBUTTONDBLCLK, WM_XBUTTONDOWN,
            },
        },
    },
    core::Interface,
};

use crate::events::handle_key_event;
use crate::graphics::NativeViewVisualPlacement;
use crate::window::WindowsWindowInner;

#[derive(Default)]
pub(crate) struct WindowsNativeViews {
    views: Vec<AttachedWindowsView>,
    focused: Option<NativeViewId>,
    reconciling_focus: bool,
    hovered: Option<NativeViewId>,
    captured: Option<NativeViewId>,
    buttons_pressed_in_view: Vec<MouseButton>,
}

struct AttachedWindowsView {
    id: NativeViewId,
    host: Rc<dyn gpui::WindowsNativeViewHost>,
    visual: IDCompositionVisual,
    visual_generation: u64,
    bounds_px: Bounds<DevicePixels>,
    clip_px: Bounds<DevicePixels>,
    visible: bool,
    scale_factor: f32,
}

impl WindowsNativeViews {
    pub(crate) fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    pub(crate) fn is_showing_any(&self) -> bool {
        self.views.iter().any(|view| view.visible)
    }

    fn find(&self, id: NativeViewId) -> Option<&AttachedWindowsView> {
        self.views.iter().find(|view| view.id == id)
    }

    fn find_mut(&mut self, id: NativeViewId) -> Option<&mut AttachedWindowsView> {
        self.views.iter_mut().find(|view| view.id == id)
    }

    fn shown(&self, id: NativeViewId) -> Option<&AttachedWindowsView> {
        self.views.iter().find(|view| view.id == id && view.visible)
    }
}

struct WindowsNativeViewBridgeImpl {
    window: Weak<WindowsWindowInner>,
    id: NativeViewId,
}

impl gpui::WindowsNativeViewBridgeInner for WindowsNativeViewBridgeImpl {
    fn notify_focused(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.handle_native_view_got_focus(self.id);
    }

    fn handle_key_down(&self, virtual_key: u32, lparam: isize) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        window.handle_native_view_key_down(self.id, virtual_key, lparam)
    }

    fn invalidate_cursor(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.handle_native_view_cursor_invalidated(self.id);
    }
}

struct Attachment {
    window: Weak<WindowsWindowInner>,
    id: NativeViewId,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.detach_windows_native_view(self.id);
    }
}

impl WindowsWindowInner {
    pub(crate) fn attach_windows_native_view(
        self: &Rc<Self>,
        id: NativeViewId,
        host: Box<dyn gpui::WindowsNativeViewHost>,
    ) -> Option<Box<dyn Any>> {
        let (visual, generation) = {
            let renderer = self.state.renderer.borrow();
            if !renderer.supports_native_views() {
                return None;
            }
            let visual = renderer.create_native_view_visual().log_err()?;
            (visual, renderer.composition_generation())
        };

        let host: Rc<dyn gpui::WindowsNativeViewHost> = Rc::from(host);
        let bridge =
            gpui::WindowsNativeViewBridge::from_inner(Rc::new(WindowsNativeViewBridgeImpl {
                window: Rc::downgrade(self),
                id,
            }));
        let scale_factor = self.state.scale_factor.get();
        let visual_ptr = NonNull::new(visual.as_raw())?;

        self.state
            .native_views
            .borrow_mut()
            .views
            .push(AttachedWindowsView {
                id,
                host: host.clone(),
                visual,
                visual_generation: generation,
                bounds_px: Bounds::default(),
                clip_px: Bounds::default(),
                visible: false,
                scale_factor,
            });

        // Invoke host hooks outside any RefCell borrow so synchronous COM
        // callbacks cannot conflict with window state borrows.
        host.set_bridge(bridge);
        host.set_visual_target(visual_ptr);

        Some(Box::new(Attachment {
            window: Rc::downgrade(self),
            id,
        }))
    }

    fn detach_windows_native_view(&self, id: NativeViewId) {
        let (removed, was_focused, was_hovered) = {
            let mut views = self.state.native_views.borrow_mut();
            let Some(index) = views.views.iter().position(|view| view.id == id) else {
                return;
            };
            let removed = views.views.remove(index);
            let was_focused = if views.focused == Some(id) {
                views.focused = None;
                true
            } else {
                false
            };
            let was_hovered = if views.hovered == Some(id) {
                views.hovered = None;
                true
            } else {
                false
            };
            if views.captured == Some(id) {
                views.captured = None;
                views.buttons_pressed_in_view.clear();
            }
            (removed, was_focused, was_hovered)
        };

        if let Ok(mut renderer) = self.state.renderer.try_borrow_mut() {
            renderer
                .remove_native_view_visual(&removed.visual)
                .log_err();
        }
        if was_focused {
            removed.host.set_focused(false);
            if !self.destroyed.get() {
                restore_gpui_win32_focus(self.hwnd);
            }
        }
        if was_hovered && !self.destroyed.get() {
            self.apply_gpui_cursor();
        }
    }

    pub(crate) fn set_focused_native_view(&self, id: Option<NativeViewId>) {
        let (to_blur, to_focus, restore_gpui_focus) = {
            let mut views = self.state.native_views.borrow_mut();
            if views.focused == id {
                return;
            }
            let prev = views.focused;
            views.focused = id;
            views.reconciling_focus = true;

            let to_blur = prev
                .filter(|prev_id| Some(*prev_id) != id)
                .and_then(|prev_id| views.find(prev_id))
                .map(|view| view.host.clone());
            let to_focus = id
                .and_then(|next_id| views.shown(next_id))
                .map(|view| view.host.clone());
            let restore_gpui_focus = to_focus.is_none() && prev.is_some();
            (to_blur, to_focus, restore_gpui_focus)
        };

        if let Some(host) = to_blur {
            host.set_focused(false);
        }
        if let Some(host) = to_focus {
            host.set_focused(true);
        } else if restore_gpui_focus && !self.destroyed.get() {
            restore_gpui_win32_focus(self.hwnd);
        }

        self.state.native_views.borrow_mut().reconciling_focus = false;
    }

    fn handle_native_view_got_focus(&self, id: NativeViewId) {
        let should_notify = {
            let views = self.state.native_views.borrow();
            !views.reconciling_focus && views.focused != Some(id) && views.shown(id).is_some()
        };
        if !should_notify {
            return;
        }
        if let Some(mut callback) = self.state.callbacks.native_view_focused.take() {
            callback(id);
            self.state.callbacks.native_view_focused.set(Some(callback));
        }
    }

    fn handle_native_view_key_down(
        &self,
        id: NativeViewId,
        virtual_key: u32,
        lparam: isize,
    ) -> bool {
        let is_focused = self.state.native_views.borrow().focused == Some(id);
        if !is_focused {
            return false;
        }
        let wparam = WPARAM(virtual_key as usize);
        let lparam = LPARAM(lparam);
        let Some(PlatformInput::KeyDown(key_down)) = handle_key_event(
            wparam,
            lparam,
            &self.state,
            |keystroke, prefer_character_input| {
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke,
                    is_held: lparam.0 & (0x1 << 30) > 0,
                    prefer_character_input,
                })
            },
        ) else {
            return false;
        };

        let Some(mut callback) = self.state.callbacks.key_down_before_native_view.take() else {
            return false;
        };
        let handled = callback(key_down);
        self.state
            .callbacks
            .key_down_before_native_view
            .set(Some(callback));
        handled
    }

    fn handle_native_view_cursor_invalidated(&self, id: NativeViewId) {
        if !self.state.cursor_visible.load(Ordering::Relaxed) {
            return;
        }
        let host = {
            let views = self.state.native_views.borrow();
            let active = views.captured.or(views.hovered);
            if active == Some(id) {
                views.find(id).map(|view| view.host.clone())
            } else {
                None
            }
        };
        if let Some(host) = host {
            if let Some(cursor_ptr) = host.cursor() {
                unsafe { SetCursor(Some(HCURSOR(cursor_ptr.as_ptr()))) };
            } else {
                self.apply_gpui_cursor();
            }
        }
    }

    pub(crate) fn sync_native_views_after_draw(&self, scene: &Scene) {
        if self.state.native_views.borrow().is_empty() {
            return;
        }

        let scale_factor = self.state.scale_factor.get();
        let mut recreated_targets: Vec<(Rc<dyn gpui::WindowsNativeViewHost>, NonNull<c_void>)> =
            Vec::new();
        let mut layout_updates: Vec<(
            Rc<dyn gpui::WindowsNativeViewHost>,
            Bounds<DevicePixels>,
            bool,
            f32,
        )> = Vec::new();
        let mut blur_hidden: Option<Rc<dyn gpui::WindowsNativeViewHost>> = None;
        let mut focus_newly_shown: Option<Rc<dyn gpui::WindowsNativeViewHost>> = None;
        let mut leave_hidden: Option<Rc<dyn gpui::WindowsNativeViewHost>> = None;

        {
            let mut renderer = self.state.renderer.borrow_mut();
            let current_generation = renderer.composition_generation();
            let supports_native_views = renderer.supports_native_views();
            let mut views = self.state.native_views.borrow_mut();

            // Recreate container visuals if GPU device recovery replaced DirectComposition.
            if supports_native_views {
                for view in &mut views.views {
                    if view.visual_generation != current_generation
                        && let Some(visual) = renderer.create_native_view_visual().log_err()
                        && let Some(ptr) = NonNull::new(visual.as_raw())
                    {
                        view.visual = visual;
                        view.visual_generation = current_generation;
                        recreated_targets.push((view.host.clone(), ptr));
                    }
                }
            }

            let mut ordered_placements = Vec::with_capacity(scene.native_views.len());
            let mut seen_ids = Vec::with_capacity(scene.native_views.len());

            for painted in &scene.native_views {
                if seen_ids.contains(&painted.id) {
                    continue;
                }
                seen_ids.push(painted.id);

                let bounds_px = scaled_bounds_to_device(painted.bounds);
                let mask_px = scaled_bounds_to_device(painted.content_mask.bounds);
                let clip_px = bounds_px.intersect(&mask_px);
                let visible = supports_native_views && !bounds_px.is_empty() && !clip_px.is_empty();

                let Some(view) = views.find_mut(painted.id) else {
                    continue;
                };
                let host = view.host.clone();
                let was_visible = view.visible;
                let changed = view.bounds_px != bounds_px
                    || view.clip_px != clip_px
                    || view.visible != visible
                    || (view.scale_factor - scale_factor).abs() > f32::EPSILON;

                view.bounds_px = bounds_px;
                view.clip_px = clip_px;
                view.visible = visible;
                view.scale_factor = scale_factor;

                if changed {
                    layout_updates.push((host.clone(), bounds_px, visible, scale_factor));
                }
                if visible && !was_visible && views.focused == Some(painted.id) {
                    focus_newly_shown = Some(host);
                } else if !visible && was_visible {
                    if views.focused == Some(painted.id) {
                        blur_hidden = Some(host.clone());
                    }
                    if views.hovered == Some(painted.id) {
                        views.hovered = None;
                        leave_hidden = Some(host);
                    }
                    if views.captured == Some(painted.id) {
                        views.captured = None;
                        views.buttons_pressed_in_view.clear();
                    }
                }

                if visible {
                    ordered_placements.push(painted.id);
                }
            }

            // Hide any attached views absent from this frame's scene.
            let focused_id = views.focused;
            let hovered_id = views.hovered;
            let captured_id = views.captured;
            let mut clear_hovered = false;
            let mut clear_captured = false;
            for view in &mut views.views {
                if seen_ids.contains(&view.id) {
                    continue;
                }
                if view.visible {
                    view.visible = false;
                    view.clip_px = Bounds::default();
                    layout_updates.push((view.host.clone(), view.bounds_px, false, scale_factor));
                    if focused_id == Some(view.id) {
                        blur_hidden = Some(view.host.clone());
                    }
                    if hovered_id == Some(view.id) {
                        clear_hovered = true;
                        leave_hidden = Some(view.host.clone());
                    }
                    if captured_id == Some(view.id) {
                        clear_captured = true;
                    }
                }
            }
            if clear_hovered {
                views.hovered = None;
            }
            if clear_captured {
                views.captured = None;
                views.buttons_pressed_in_view.clear();
            }

            let placements: Vec<NativeViewVisualPlacement<'_>> = ordered_placements
                .iter()
                .filter_map(|id| views.find(*id))
                .map(|view| NativeViewVisualPlacement {
                    visual: &view.visual,
                    bounds: view.bounds_px,
                    clip_bounds: view.clip_px,
                    visible: view.visible,
                })
                .collect();

            renderer.sync_native_view_visuals(&placements).log_err();
        }

        // Notify hosts outside both renderer and native_views borrows.
        for (host, visual_ptr) in recreated_targets {
            host.set_visual_target(visual_ptr);
        }
        for (host, bounds_px, visible, scale_factor) in layout_updates {
            host.set_layout(bounds_px, visible, scale_factor);
        }
        if let Some(host) = leave_hidden {
            host.on_mouse_message(WM_MOUSELEAVE, 0, 0, 0);
            self.apply_gpui_cursor();
        }
        if let Some(host) = blur_hidden {
            host.set_focused(false);
            restore_gpui_win32_focus(self.hwnd);
        }
        if let Some(host) = focus_newly_shown {
            self.state.native_views.borrow_mut().reconciling_focus = true;
            host.set_focused(true);
            self.state.native_views.borrow_mut().reconciling_focus = false;
        }
    }

    pub(crate) fn notify_native_views_window_moved(&self) {
        let hosts: Vec<Rc<dyn gpui::WindowsNativeViewHost>> = {
            let views = self.state.native_views.borrow();
            if views.is_empty() {
                return;
            }
            views
                .views
                .iter()
                .filter(|view| view.visible)
                .map(|view| view.host.clone())
                .collect()
        };
        for host in hosts {
            host.on_window_moved();
        }
    }

    pub(crate) fn hit_test_native_view(&self, position: Point<Pixels>) -> Option<NativeViewId> {
        if !self.state.native_views.borrow().is_showing_any() {
            return None;
        }
        let mut callback = self.state.callbacks.hit_test_native_view.take()?;
        let id = callback(position);
        self.state
            .callbacks
            .hit_test_native_view
            .set(Some(callback));
        id.filter(|id| self.state.native_views.borrow().shown(*id).is_some())
    }

    /// Routes `WM_MOUSEMOVE` to a captured or hovered native view.
    ///
    /// Returns `Some(true)` if the event was handled completely (skip GPUI dispatch),
    /// `Some(false)` if the pointer just entered a native view (caller should still
    /// dispatch one GPUI `MouseMove` so elements outside un-hover), or `None` when
    /// no native view owns the pointer.
    pub(crate) fn route_mouse_move_to_native_view(
        &self,
        logical_position: Point<Pixels>,
        x_px: i32,
        y_px: i32,
        wparam: WPARAM,
        has_pressed_button: bool,
    ) -> Option<bool> {
        if self.state.native_views.borrow().is_empty() {
            return None;
        }

        // Handle active mouse capture (drag/selection inside a native view).
        let captured = {
            let mut views = self.state.native_views.borrow_mut();
            if let Some(captured_id) = views.captured {
                if !has_pressed_button {
                    views.captured = None;
                    views.buttons_pressed_in_view.clear();
                    None
                } else {
                    views
                        .find(captured_id)
                        .map(|view| (view.host.clone(), view.bounds_px.origin))
                }
            } else {
                None
            }
        };
        if let Some((host, origin)) = captured {
            host.on_mouse_message(WM_MOUSEMOVE, wparam.0, x_px - origin.x.0, y_px - origin.y.0);
            return Some(true);
        }

        let hit_id = self.hit_test_native_view(logical_position);
        let (prev_leave, target, just_entered, left_to_gpui) = {
            let mut views = self.state.native_views.borrow_mut();
            let prev_id = views.hovered;
            let prev_leave = if prev_id != hit_id {
                prev_id
                    .and_then(|id| views.find(id))
                    .map(|view| view.host.clone())
            } else {
                None
            };
            views.hovered = hit_id;
            let target = hit_id
                .and_then(|id| views.shown(id))
                .map(|view| (view.host.clone(), view.bounds_px.origin));
            let just_entered = prev_id.is_none() && hit_id.is_some();
            let left_to_gpui = prev_id.is_some() && hit_id.is_none();
            (prev_leave, target, just_entered, left_to_gpui)
        };

        if let Some(prev_host) = prev_leave {
            prev_host.on_mouse_message(WM_MOUSELEAVE, 0, 0, 0);
        }
        if let Some((host, origin)) = target {
            host.on_mouse_message(WM_MOUSEMOVE, wparam.0, x_px - origin.x.0, y_px - origin.y.0);
            if just_entered && self.state.cursor_visible.load(Ordering::Relaxed) {
                if let Some(cursor_ptr) = host.cursor() {
                    unsafe { SetCursor(Some(HCURSOR(cursor_ptr.as_ptr()))) };
                }
            }
            return Some(!just_entered);
        }
        if left_to_gpui {
            self.apply_gpui_cursor();
        }
        None
    }

    pub(crate) fn route_mouse_leave_to_native_view(&self) {
        let host = {
            let mut views = self.state.native_views.borrow_mut();
            if views.captured.is_some() {
                return;
            }
            views
                .hovered
                .take()
                .and_then(|id| views.find(id))
                .map(|view| view.host.clone())
        };
        if let Some(host) = host {
            host.on_mouse_message(WM_MOUSELEAVE, 0, 0, 0);
        }
    }

    pub(crate) fn route_mouse_down_to_native_view(
        &self,
        id: NativeViewId,
        button: MouseButton,
        msg: u32,
        wparam: WPARAM,
        x_px: i32,
        y_px: i32,
        click_count: usize,
    ) -> bool {
        let target = {
            let mut views = self.state.native_views.borrow_mut();
            let Some(view) = views.shown(id) else {
                return false;
            };
            let target = (view.host.clone(), view.bounds_px.origin);
            views.captured = Some(id);
            if !views.buttons_pressed_in_view.contains(&button) {
                views.buttons_pressed_in_view.push(button);
            }
            target
        };
        let forwarded_msg = if click_count > 1 && click_count.is_multiple_of(2) {
            match msg {
                WM_LBUTTONDOWN => WM_LBUTTONDBLCLK,
                WM_RBUTTONDOWN => WM_RBUTTONDBLCLK,
                WM_MBUTTONDOWN => WM_MBUTTONDBLCLK,
                WM_XBUTTONDOWN => WM_XBUTTONDBLCLK,
                other => other,
            }
        } else {
            msg
        };
        target.0.on_mouse_message(
            forwarded_msg,
            wparam.0,
            x_px - target.1.x.0,
            y_px - target.1.y.0,
        );
        true
    }

    pub(crate) fn route_mouse_up_to_native_view(
        &self,
        button: MouseButton,
        msg: u32,
        wparam: WPARAM,
        x_px: i32,
        y_px: i32,
    ) -> bool {
        let target = {
            let mut views = self.state.native_views.borrow_mut();
            let Some(captured_id) = views.captured else {
                return false;
            };
            let before = views.buttons_pressed_in_view.len();
            views
                .buttons_pressed_in_view
                .retain(|pressed| *pressed != button);
            if views.buttons_pressed_in_view.len() == before {
                return false;
            }
            if views.buttons_pressed_in_view.is_empty() {
                views.captured = None;
            }
            views
                .find(captured_id)
                .map(|view| (view.host.clone(), view.bounds_px.origin))
        };
        if let Some((host, origin)) = target {
            host.on_mouse_message(msg, wparam.0, x_px - origin.x.0, y_px - origin.y.0);
            true
        } else {
            false
        }
    }

    pub(crate) fn handle_native_view_capture_changed(&self) {
        let mut views = self.state.native_views.borrow_mut();
        views.captured = None;
        views.buttons_pressed_in_view.clear();
    }

    pub(crate) fn route_mouse_wheel_to_native_view(
        &self,
        logical_position: Point<Pixels>,
        msg: u32,
        wparam: WPARAM,
        x_px: i32,
        y_px: i32,
    ) -> bool {
        let Some(id) = self.hit_test_native_view(logical_position) else {
            return false;
        };
        let target = {
            let views = self.state.native_views.borrow();
            views
                .shown(id)
                .map(|view| (view.host.clone(), view.bounds_px.origin))
        };
        let Some((host, origin)) = target else {
            return false;
        };
        host.on_mouse_wheel(msg, wparam.0, x_px - origin.x.0, y_px - origin.y.0)
    }

    pub(crate) fn native_view_cursor(&self) -> Option<HCURSOR> {
        let host = {
            let views = self.state.native_views.borrow();
            let active = views.captured.or(views.hovered)?;
            views.find(active).map(|view| view.host.clone())?
        };
        host.cursor().map(|ptr| HCURSOR(ptr.as_ptr()))
    }

    fn apply_gpui_cursor(&self) {
        let cursor = if self.state.cursor_visible.load(Ordering::Relaxed) {
            self.state.current_cursor.get()
        } else {
            None
        };
        unsafe { SetCursor(cursor) };
    }
}

fn scaled_bounds_to_device(bounds: Bounds<gpui::ScaledPixels>) -> Bounds<DevicePixels> {
    let left = bounds.origin.x.0.round() as i32;
    let top = bounds.origin.y.0.round() as i32;
    let right = (bounds.origin.x.0 + bounds.size.width.0).round() as i32;
    let bottom = (bounds.origin.y.0 + bounds.size.height.0).round() as i32;
    Bounds {
        origin: point(DevicePixels(left), DevicePixels(top)),
        size: size(
            DevicePixels((right - left).max(0)),
            DevicePixels((bottom - top).max(0)),
        ),
    }
}

fn restore_gpui_win32_focus(hwnd: HWND) {
    unsafe {
        if GetForegroundWindow() != hwnd {
            return;
        }
        let current_focus = GetFocus();
        if current_focus != hwnd
            && (current_focus.is_invalid() || IsChild(hwnd, current_focus).as_bool())
        {
            let _ = SetFocus(Some(hwnd));
        }
    }
}

pub(crate) type NativeViewsCell = RefCell<WindowsNativeViews>;
