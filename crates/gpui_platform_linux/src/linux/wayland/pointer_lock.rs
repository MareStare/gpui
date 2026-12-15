//! The pointer lock of Wayland, through the pointer constraints and relative pointer
//! protocols.

use gpui::{Pixels, Point, point, px};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};

use super::client::{WaylandClientState, WaylandClientStatePtr};
use super::window::WaylandWindowStatePtr;

/// Holds the cursor at a point of the window under the mouse.
pub(super) struct PointerLock {
    pub(super) window: WaylandWindowStatePtr,

    /// The point that the lock holds the cursor at.
    pub(super) at: Point<Pixels>,

    /// The compositor holds the cursor. Until then, the cursor moves the mouse as with no
    /// lock.
    pub(super) active: bool,
    locked_pointer: zwp_locked_pointer_v1::ZwpLockedPointerV1,
    relative_pointer: zwp_relative_pointer_v1::ZwpRelativePointerV1,
}

impl PointerLock {
    pub(super) fn destroy(&self) {
        self.relative_pointer.destroy();
        self.locked_pointer.destroy();
    }
}

impl WaylandClientStatePtr {
    /// Holds the cursor at `at` in the window, or releases it with `None`. Returns whether
    /// the cursor is held.
    pub(super) fn set_pointer_lock(
        &self,
        window: &WaylandWindowStatePtr,
        at: Option<Point<Pixels>>,
    ) -> bool {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let Some(at) = at else {
            state.end_pointer_lock(|lock| lock.window.ptr_eq(window));
            return false;
        };
        // The pointer has one lock.
        if !state.is_mouse_over(window) || state.pointer_lock.is_some() {
            return false;
        }
        let globals = &state.globals;
        let (Some(constraints), Some(relative_pointer_manager), Some(wl_pointer)) = (
            &globals.pointer_constraints,
            &globals.relative_pointer_manager,
            &state.wl_pointer,
        ) else {
            return false;
        };
        let surface = window.surface();
        let locked_pointer = constraints.lock_pointer(
            &surface,
            wl_pointer,
            None,
            zwp_pointer_constraints_v1::Lifetime::Oneshot,
            &globals.qh,
            (),
        );
        locked_pointer.set_cursor_position_hint(at.x.into(), at.y.into());
        // The hint applies on the next commit of the surface.
        surface.commit();
        let relative_pointer =
            relative_pointer_manager.get_relative_pointer(wl_pointer, &globals.qh, ());
        state.pointer_lock = Some(PointerLock {
            window: window.clone(),
            at,
            active: false,
            locked_pointer,
            relative_pointer,
        });
        true
    }
}

impl WaylandClientState {
    /// Ends the pointer lock if `ends` holds for it. The position hint of the lock puts the
    /// cursor at its point. Returns the window of the lock.
    pub(super) fn end_pointer_lock(
        &mut self,
        ends: impl FnOnce(&PointerLock) -> bool,
    ) -> Option<WaylandWindowStatePtr> {
        let lock = self.pointer_lock.take_if(|lock| ends(lock))?;
        if lock.active {
            self.mouse_location = Some(lock.at);
            lock.window.set_pointer_position(Some(lock.at));
        }
        lock.destroy();
        Some(lock.window)
    }
}

delegate_noop!(WaylandClientStatePtr: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(WaylandClientStatePtr: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        locked_pointer: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                if let Some(lock) = state
                    .pointer_lock
                    .as_mut()
                    .filter(|lock| lock.locked_pointer == *locked_pointer)
                {
                    lock.active = true;
                }
            }
            // The compositor ends a lock, such as when the user breaks it. The absolute
            // motion moves the mouse again.
            zwp_locked_pointer_v1::Event::Unlocked => {
                let unlocked =
                    state.end_pointer_lock(|lock| lock.locked_pointer == *locked_pointer);
                drop(state);
                if let Some(window) = unlocked {
                    window.pointer_unlocked();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        relative_pointer: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event else {
            return;
        };
        let client = this.get_client();
        let mut state = client.borrow_mut();
        // A tool in the window moves the same virtual pointer.
        let Some(position) = state
            .pointer_lock
            .as_ref()
            .filter(|lock| lock.active && lock.relative_pointer == *relative_pointer)
            .and_then(|lock| lock.window.pointer_position())
        else {
            return;
        };
        let position = position + point(px(dx as f32), px(dy as f32));
        if let Some((window, input)) = state.move_mouse(position) {
            drop(state);
            this.mouse_takes_pointer();
            window.handle_input(input);
        }
    }
}
