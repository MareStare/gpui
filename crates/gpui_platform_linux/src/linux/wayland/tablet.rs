//! Pen input from the tablet protocol, `zwp_tablet_v2`.
//!
//! The compositor gives the events of a pen to a client that binds the
//! tablet seat as tablet tool events only, with no pointer events. So each
//! tool makes the mouse events of its window, as GTK does in
//! `tablet_tool_handle_frame` of `gdk/wayland/gdkseat-wayland.c`:
//! <https://gitlab.gnome.org/GNOME/gtk/-/blob/main/gdk/wayland/gdkseat-wayland.c>.
//! The tip is the left button. The barrel buttons are the middle and the
//! right button, in the order of GTK and Qt, and the third is the back
//! button, as in GTK. The buttons of a mouse tool keep their meaning.
//!
//! The events of a tool come in groups that end with a `frame` event. The
//! tool applies each group at its frame.

use super::{
    ClickState, WaylandClientStatePtr,
    image_cursor::{CursorBuffers, CursorDevice, CursorSurface, CursorTarget},
    serial::{SerialKind, SerialTracker},
    window::WaylandWindowStatePtr,
};
use crate::linux::Globals;
use gpui::{
    CursorRequest, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent,
    PenEvent, Pixels, PlatformInput, Point, point, px,
};
use gpui_util::collections::FxHashMap;
use wayland_backend::{client::ObjectId, protocol::WEnum};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child, protocol::wl_seat::WlSeat,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ButtonState, Capability, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

/// The barrel buttons of a pen, from `linux/input-event-codes.h`.
const BTN_STYLUS3: u32 = 0x149;
const BTN_STYLUS: u32 = 0x14b;
const BTN_STYLUS2: u32 = 0x14c;

/// The highest pressure of the protocol.
const MAX_PRESSURE: f32 = 65535.0;

/// The parts of the client state that the tablet events use.
pub(super) struct TabletContext<'a> {
    pub tablets: &'a mut Tablets,
    pub globals: &'a Globals,
    pub windows: &'a FxHashMap<ObjectId, WaylandWindowStatePtr>,
    pub serial_tracker: &'a mut SerialTracker,
    pub cursor_buffers: &'a mut CursorBuffers,

    /// The cursor of the windows. None until a window sets one.
    pub cursor: Option<&'a CursorRequest>,

    /// The window where the compositor holds the cursor of the mouse in a pointer lock.
    pub locked_window: Option<&'a WaylandWindowStatePtr>,
}

/// The tablet seat of the client and its devices.
pub(crate) struct Tablets {
    seat: Option<ZwpTabletSeatV2>,
    tablets: Vec<ZwpTabletV2>,
    tools: FxHashMap<ObjectId, TabletTool>,
    pads: Vec<Pad>,
}

impl Tablets {
    pub(crate) fn new(
        manager: Option<&ZwpTabletManagerV2>,
        seat: &WlSeat,
        qh: &QueueHandle<WaylandClientStatePtr>,
    ) -> Self {
        Self {
            seat: manager.map(|manager| manager.get_tablet_seat(seat, qh, ())),
            tablets: Vec::new(),
            tools: FxHashMap::default(),
            pads: Vec::new(),
        }
    }

    /// Removes the devices of the old seat and gets the tablet seat of `seat`. Returns the
    /// steps of the tools that leave a window.
    pub(crate) fn rebind(
        &mut self,
        manager: Option<&ZwpTabletManagerV2>,
        seat: &WlSeat,
        qh: &QueueHandle<WaylandClientStatePtr>,
        locked_window: Option<&WaylandWindowStatePtr>,
    ) -> Vec<ToolSteps> {
        let exits = self
            .tools
            .drain()
            .filter_map(|(_, tool)| tool.remove(locked_window))
            .collect();
        for tablet in self.tablets.drain(..) {
            tablet.destroy();
        }
        for pad in self.pads.drain(..) {
            pad.destroy();
        }
        if let Some(seat) = self.seat.take() {
            seat.destroy();
        }
        *self = Self::new(manager, seat, qh);
        exits
    }

    /// Gives the pointer to the mouse. Returns the windows of the tools that leave them.
    fn yield_to_mouse(&mut self) -> Vec<WaylandWindowStatePtr> {
        self.tools
            .values_mut()
            .filter(|tool| tool.state.near && !tool.state.yielded)
            .filter_map(|tool| {
                tool.state.yielded = true;
                tool.window.clone()
            })
            .collect()
    }

    fn group_mut(&mut self, group: &ZwpTabletPadGroupV2) -> Option<&mut PadGroup> {
        self.pads
            .iter_mut()
            .flat_map(|pad| &mut pad.groups)
            .find(|known| known.group == *group)
    }

    /// Forgets `window` in the tools near it. The compositor sends them
    /// no `proximity_out` for a destroyed surface.
    pub(crate) fn drop_window(&mut self, window: &WaylandWindowStatePtr) {
        for tool in self.tools.values_mut() {
            if tool.window.as_ref().is_some_and(|near| near.ptr_eq(window)) {
                tool.window = None;
                tool.state.reset();
            }
        }
    }

    /// Shows `cursor` as the cursor of each tool near a window.
    pub(crate) fn set_cursor(&self, cursor: &CursorRequest, buffers: &mut CursorBuffers) {
        for tool in self.tools.values() {
            tool.set_cursor(cursor, buffers);
        }
    }
}

/// A pad of the tablet seat. It gives nothing that a window uses.
struct Pad {
    pad: ZwpTabletPadV2,
    groups: Vec<PadGroup>,
}

impl Pad {
    fn destroy(&self) {
        for group in &self.groups {
            group.destroy();
        }
        self.pad.destroy();
    }
}

/// A group of the buttons, rings and strips of a pad.
struct PadGroup {
    group: ZwpTabletPadGroupV2,
    rings: Vec<ZwpTabletPadRingV2>,
    strips: Vec<ZwpTabletPadStripV2>,
}

impl PadGroup {
    fn destroy(&self) {
        for ring in &self.rings {
            ring.destroy();
        }
        for strip in &self.strips {
            strip.destroy();
        }
        self.group.destroy();
    }
}

/// A tool of the tablet seat and the window that it is near.
struct TabletTool {
    tool: ZwpTabletToolV2,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,

    /// A surface takes the cursor role of one device only.
    cursor_surface: CursorSurface,
    window: Option<WaylandWindowStatePtr>,

    /// The serial of the last `proximity_in`. The cursor requests need it.
    enter_serial: u32,
    state: ToolState,
}

impl TabletTool {
    fn new(
        tool: ZwpTabletToolV2,
        globals: &Globals,
        qh: &QueueHandle<WaylandClientStatePtr>,
    ) -> Self {
        Self {
            cursor_shape_device: globals
                .cursor_shape_manager
                .as_ref()
                .map(|manager| manager.get_tablet_tool_v2(&tool, qh, ())),
            cursor_surface: CursorSurface::new(globals),
            tool,
            window: None,
            enter_serial: 0,
            state: ToolState::new(),
        }
    }

    fn set_cursor(&self, cursor: &CursorRequest, buffers: &mut CursorBuffers) {
        let Some(window) = &self.window else {
            return;
        };
        let target = CursorTarget {
            device: CursorDevice::TabletTool(&self.tool),
            shape_device: self.cursor_shape_device.as_ref(),
            serial: self.enter_serial,
            scale: &|| window.primary_output_scale(),
        };
        self.cursor_surface.show_cursor(cursor, buffers, target);
    }

    /// Applies the events since the last frame. Returns the steps for the window of the tool.
    fn frame(&mut self, locked_window: Option<&WaylandWindowStatePtr>) -> Option<ToolSteps> {
        let locked = locked_window
            .zip(self.window.as_ref())
            .is_some_and(|(locked, window)| locked.ptr_eq(window));
        let mut pointer = self
            .window
            .as_ref()
            .and_then(|window| window.pointer_position());
        let steps = self.state.frame(&mut pointer, locked);
        let window = if self.state.near {
            self.window.clone()
        } else {
            self.window.take()
        }?;
        window.set_pointer_position(pointer);
        Some(ToolSteps { window, steps })
    }

    /// Ends the proximity of the tool and destroys it. The compositor sends no
    /// `proximity_out` for a removed tool. Returns the steps for the window of the tool.
    fn remove(mut self, locked_window: Option<&WaylandWindowStatePtr>) -> Option<ToolSteps> {
        self.state.pending.proximity_out = true;
        let exit = self.frame(locked_window);
        if let Some(device) = &self.cursor_shape_device {
            device.destroy();
        }
        self.tool.destroy();
        exit
    }
}

/// The steps of one frame of a tool and the window that gets them.
pub(crate) struct ToolSteps {
    window: WaylandWindowStatePtr,
    steps: Vec<Step>,
}

impl ToolSteps {
    pub(crate) fn dispatch(self, client: &WaylandClientStatePtr) {
        client.dispatch_tool_steps(&self.window, self.steps);
    }
}

/// The events of a tool since its last frame.
#[derive(Debug, Default)]
struct Pending {
    proximity_in: bool,
    proximity_out: bool,
    motion: Option<Point<Pixels>>,
    pressure: Option<f32>,
    down: bool,
    up: bool,
    buttons: Vec<(MouseButton, bool)>,
}

/// What a window gets from one frame of a tool, in order.
#[derive(Debug, PartialEq)]
enum Step {
    Pen(PenEvent),

    /// The window is hovered, or no more.
    Hover(bool),
    Move {
        position: Point<Pixels>,
        pressed: Option<MouseButton>,
    },
    Press {
        button: MouseButton,
        position: Point<Pixels>,
        click_count: usize,
    },
    Release {
        button: MouseButton,
        position: Point<Pixels>,
        click_count: usize,
    },

    /// The tool left. It released its buttons before.
    Exit(Point<Pixels>),
}

/// The state of a tool that its frames change.
#[derive(Debug, Default)]
struct ToolState {
    near: bool,
    down: bool,

    /// Where the tip of the tool is.
    position: Point<Pixels>,

    /// Where the events of the tool are. It is the tip, or the virtual pointer of a lock.
    at: Point<Pixels>,
    pressure: f32,

    /// The buttons that the tool holds, in the order of their presses. The tip is the left
    /// button.
    held: Vec<MouseButton>,

    /// The button that the moves of the tool give: the left button while it is held, else
    /// the first held button.
    pressed: Option<MouseButton>,

    /// The mouse moved since the last frame of the tool. The window got `PenEvent::Leave`.
    yielded: bool,

    /// The clicks of the tool. They do not join the clicks of the mouse.
    click: ClickState,
    pending: Pending,
}

impl ToolState {
    /// Applies the events since the last frame. The tool moves `pointer`, the last position of
    /// the mouse or a tool on its window. While `locked`, the motion of the tool moves the
    /// virtual pointer, as the relative motion of the mouse does. The compositor holds only the
    /// cursor of the mouse.
    fn frame(&mut self, pointer: &mut Option<Point<Pixels>>, locked: bool) -> Vec<Step> {
        let pending = std::mem::take(&mut self.pending);
        let mut steps = Vec::new();
        let was_near = self.near;
        self.near |= pending.proximity_in;
        if !self.near {
            return steps;
        }
        let tip = pending.motion.unwrap_or(self.position);
        let motion = if was_near {
            tip - self.position
        } else {
            Point::default()
        };
        self.position = tip;
        self.at = match *pointer {
            Some(pointer) if locked => pointer + motion,
            _ => tip,
        };
        if locked || pending.motion.is_some() || pending.proximity_in {
            *pointer = Some(self.at);
        }
        if let Some(pressure) = pending.pressure {
            self.pressure = pressure;
        }
        if pending.proximity_in {
            steps.push(Step::Hover(true));
        }
        let pressure_changed = self.down && pending.pressure.is_some();
        let resumed = std::mem::take(&mut self.yielded);
        if pending.proximity_in || pending.motion.is_some() || pressure_changed || resumed {
            steps.push(Step::Pen(self.pen()));
            steps.push(Step::Move {
                position: self.at,
                pressed: self.pressed,
            });
        }
        if pending.down && !self.down {
            self.down = true;
            steps.push(Step::Pen(self.pen()));
            steps.push(self.press(MouseButton::Left));
        }
        for (button, press) in pending.buttons {
            if press {
                steps.push(self.press(button));
            } else {
                steps.push(self.release(button));
            }
        }
        if (pending.up || pending.proximity_out) && self.down {
            self.down = false;
            steps.push(Step::Pen(PenEvent::Hover));
            steps.push(self.release(MouseButton::Left));
        }
        if pending.proximity_out {
            while let Some(&button) = self.held.first() {
                steps.push(self.release(button));
            }
            self.near = false;
            steps.push(Step::Pen(PenEvent::Leave));
            steps.push(Step::Exit(self.at));
            steps.push(Step::Hover(false));
        }
        steps
    }

    fn pen(&self) -> PenEvent {
        if self.down {
            PenEvent::Touch {
                position: self.at,
                pressure: self.pressure,
            }
        } else {
            PenEvent::Hover
        }
    }

    fn press(&mut self, button: MouseButton) -> Step {
        self.hold(button, true);
        Step::Press {
            button,
            position: self.at,
            click_count: self.click.press(button, self.at),
        }
    }

    fn release(&mut self, button: MouseButton) -> Step {
        self.hold(button, false);
        Step::Release {
            button,
            position: self.at,
            click_count: self.click.count(),
        }
    }

    fn hold(&mut self, button: MouseButton, held: bool) {
        self.held.retain(|other| *other != button);
        if held {
            self.held.push(button);
        }
        self.pressed = if self.held.contains(&MouseButton::Left) {
            Some(MouseButton::Left)
        } else {
            self.held.first().copied()
        };
    }

    /// A tool with no pressure axis touches at full pressure. The pressure axis sets the
    /// pressure to 0 when the tool is added.
    fn new() -> Self {
        Self {
            pressure: 1.0,
            ..Self::default()
        }
    }

    /// Forgets the proximity, the buttons and the events of the tool. Keeps its pressure.
    fn reset(&mut self) {
        *self = Self {
            pressure: self.pressure,
            ..Self::default()
        };
    }
}

/// The mouse button of a button of a tool.
fn tool_button(button: u32) -> Option<MouseButton> {
    match button {
        BTN_STYLUS => Some(MouseButton::Middle),
        BTN_STYLUS2 => Some(MouseButton::Right),
        BTN_STYLUS3 => Some(MouseButton::Navigate(gpui::NavigationDirection::Back)),
        _ => super::linux_button_to_gpui(button),
    }
}

impl Dispatch<ZwpTabletManagerV2, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &ZwpTabletManagerV2,
        _: <ZwpTabletManagerV2 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let context = state.tablet_context();
        match event {
            zwp_tablet_seat_v2::Event::TabletAdded { id: tablet } => {
                context.tablets.tablets.push(tablet);
            }
            zwp_tablet_seat_v2::Event::ToolAdded { id: tool } => {
                let tool = TabletTool::new(tool, context.globals, qh);
                context.tablets.tools.insert(tool.tool.id(), tool);
            }
            zwp_tablet_seat_v2::Event::PadAdded { id: pad } => {
                context.tablets.pads.push(Pad {
                    pad,
                    groups: Vec::new(),
                });
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletToolV2, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let context = state.tablet_context();
        let Some(entry) = context.tablets.tools.get_mut(&tool.id()) else {
            return;
        };
        let pending = &mut entry.state.pending;
        let press_serial = match event {
            zwp_tablet_tool_v2::Event::ProximityIn {
                serial, surface, ..
            } => {
                let Some(window) = context.windows.get(&surface.id()).cloned() else {
                    return;
                };
                entry.window = Some(window);
                entry.enter_serial = serial;
                pending.proximity_in = true;
                let cursor = context.cursor.cloned().unwrap_or_default();
                entry.set_cursor(&cursor, context.cursor_buffers);
                None
            }
            zwp_tablet_tool_v2::Event::ProximityOut => {
                pending.proximity_out = true;
                None
            }
            zwp_tablet_tool_v2::Event::Down { serial } => {
                pending.down = true;
                Some(serial)
            }
            zwp_tablet_tool_v2::Event::Up => {
                pending.up = true;
                None
            }
            zwp_tablet_tool_v2::Event::Motion { x, y } => {
                pending.motion = Some(point(px(x as f32), px(y as f32)));
                None
            }
            zwp_tablet_tool_v2::Event::Pressure { pressure } => {
                pending.pressure = Some(pressure as f32 / MAX_PRESSURE);
                None
            }
            zwp_tablet_tool_v2::Event::Capability {
                capability: WEnum::Value(Capability::Pressure),
            } => {
                entry.state.pressure = 0.0;
                None
            }
            zwp_tablet_tool_v2::Event::Button {
                serial,
                button,
                state: WEnum::Value(button_state),
            } => {
                let Some(button) = tool_button(button) else {
                    return;
                };
                let press = button_state == ButtonState::Pressed;
                pending.buttons.push((button, press));
                press.then_some(serial)
            }
            zwp_tablet_tool_v2::Event::Frame { .. } => {
                let steps = entry.frame(context.locked_window);
                drop(state);
                if let Some(steps) = steps {
                    steps.dispatch(this);
                }
                return;
            }
            zwp_tablet_tool_v2::Event::Removed => {
                let entry = context.tablets.tools.remove(&tool.id());
                let exit = entry.and_then(|entry| entry.remove(context.locked_window));
                drop(state);
                if let Some(exit) = exit {
                    exit.dispatch(this);
                }
                return;
            }
            _ => None,
        };
        // Requests such as popup grabs and window moves need the serial of a press.
        if let Some(serial) = press_serial {
            let surface = entry.window.as_ref().map(|window| window.surface());
            context.serial_tracker.update_with_focused_surface(
                SerialKind::MousePress,
                serial,
                surface,
            );
        }
    }
}

impl WaylandClientStatePtr {
    /// Gives `window` the pen and mouse events of one frame of a tool.
    fn dispatch_tool_steps(&self, window: &WaylandWindowStatePtr, steps: Vec<Step>) {
        let client = self.get_client();
        for step in steps {
            let modifiers = client.borrow().modifiers;
            let input = match step {
                Step::Pen(pen) => {
                    window.handle_pen(pen);
                    continue;
                }
                Step::Hover(hovered) => {
                    // The mouse keeps the window hovered when it is there too.
                    if !client.borrow().is_mouse_over(window) {
                        window.set_hovered(hovered);
                    }
                    continue;
                }
                Step::Move { position, pressed } => PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: pressed,
                    modifiers,
                }),
                Step::Press {
                    button,
                    position,
                    click_count,
                } => {
                    self.end_composition_for_press(&client, client.borrow_mut());
                    PlatformInput::MouseDown(MouseDownEvent {
                        button,
                        position,
                        modifiers,
                        click_count,
                        first_mouse: false,
                    })
                }
                Step::Release {
                    button,
                    position,
                    click_count,
                } => PlatformInput::MouseUp(MouseUpEvent {
                    button,
                    position,
                    modifiers,
                    click_count,
                }),
                Step::Exit(position) => PlatformInput::MouseExited(MouseExitEvent {
                    position,
                    pressed_button: None,
                    modifiers,
                }),
            };
            window.handle_input(input);
        }
    }

    /// Gives `PenEvent::Leave` to the windows of the tools near them, as the mouse moves the
    /// pointer. The next frame of a tool gives the pen again.
    pub(super) fn mouse_takes_pointer(&self) {
        let windows = self
            .get_client()
            .borrow_mut()
            .tablet_context()
            .tablets
            .yield_to_mouse();
        for window in windows {
            window.handle_pen(PenEvent::Leave);
        }
    }
}

/// The tablets give nothing that a window uses.
impl Dispatch<ZwpTabletV2, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        tablet: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_v2::Event::Removed = event {
            let client = this.get_client();
            let mut state = client.borrow_mut();
            state
                .tablet_context()
                .tablets
                .tablets
                .retain(|known| known != tablet);
            tablet.destroy();
        }
    }
}

impl Dispatch<ZwpTabletPadV2, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        pad: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let pads = &mut state.tablet_context().tablets.pads;
        let Some(index) = pads.iter().position(|known| known.pad == *pad) else {
            return;
        };
        match event {
            zwp_tablet_pad_v2::Event::Group { pad_group } => {
                pads[index].groups.push(PadGroup {
                    group: pad_group,
                    rings: Vec::new(),
                    strips: Vec::new(),
                });
            }
            zwp_tablet_pad_v2::Event::Removed => {
                pads.swap_remove(index).destroy();
            }
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        group: &ZwpTabletPadGroupV2,
        event: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        let Some(known) = state.tablet_context().tablets.group_mut(group) else {
            return;
        };
        match event {
            zwp_tablet_pad_group_v2::Event::Ring { ring } => known.rings.push(ring),
            zwp_tablet_pad_group_v2::Event::Strip { strip } => known.strips.push(strip),
            _ => {}
        }
    }

    event_created_child!(WaylandClientStatePtr, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadRingV2, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadRingV2,
        _: <ZwpTabletPadRingV2 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletPadStripV2, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadStripV2,
        _: <ZwpTabletPadStripV2 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    #[test]
    fn a_stroke_gives_pen_samples_before_its_mouse_events() {
        let mut tool = ToolState::default();
        let mut pointer = None;
        tool.pending.motion = Some(at(5.0, 6.0));
        assert_eq!(
            tool.frame(&mut pointer, false),
            [],
            "a motion with no proximity"
        );

        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(10.5, 20.25));
        tool.pending.pressure = Some(0.0);
        let hover = Step::Move {
            position: at(10.5, 20.25),
            pressed: None,
        };
        assert_eq!(
            tool.frame(&mut pointer, false),
            [Step::Hover(true), Step::Pen(PenEvent::Hover), hover]
        );

        tool.pending.down = true;
        tool.pending.pressure = Some(0.25);
        let touch = PenEvent::Touch {
            position: at(10.5, 20.25),
            pressure: 0.25,
        };
        let press = Step::Press {
            button: MouseButton::Left,
            position: at(10.5, 20.25),
            click_count: 1,
        };
        assert_eq!(tool.frame(&mut pointer, false), [Step::Pen(touch), press]);

        // A change of pressure alone is a sample too.
        tool.pending.pressure = Some(0.5);
        let touch = PenEvent::Touch {
            position: at(10.5, 20.25),
            pressure: 0.5,
        };
        let drag = Step::Move {
            position: at(10.5, 20.25),
            pressed: Some(MouseButton::Left),
        };
        assert_eq!(tool.frame(&mut pointer, false), [Step::Pen(touch), drag]);

        tool.pending.motion = Some(at(12.0, 21.0));
        tool.pending.up = true;
        let touch = PenEvent::Touch {
            position: at(12.0, 21.0),
            pressure: 0.5,
        };
        let drag = Step::Move {
            position: at(12.0, 21.0),
            pressed: Some(MouseButton::Left),
        };
        let release = Step::Release {
            button: MouseButton::Left,
            position: at(12.0, 21.0),
            click_count: 1,
        };
        assert_eq!(
            tool.frame(&mut pointer, false),
            [Step::Pen(touch), drag, Step::Pen(PenEvent::Hover), release]
        );
        assert_eq!(pointer, Some(at(12.0, 21.0)), "the tool moves the pointer");
    }

    #[test]
    fn a_tool_in_a_pointer_lock_moves_the_virtual_pointer_by_its_motion() {
        let mut tool = ToolState::default();
        let mut pointer = Some(at(100.0, 50.0));
        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(10.0, 20.0));
        tool.frame(&mut pointer, true);
        assert_eq!(
            pointer,
            Some(at(100.0, 50.0)),
            "the tool comes near at the pointer"
        );

        tool.pending.motion = Some(at(13.0, 24.0));
        tool.pending.down = true;
        tool.pending.pressure = Some(0.5);
        let at_pointer = at(103.0, 54.0);
        let touch = PenEvent::Touch {
            position: at_pointer,
            pressure: 0.5,
        };
        let drag = Step::Move {
            position: at_pointer,
            pressed: None,
        };
        let press = Step::Press {
            button: MouseButton::Left,
            position: at_pointer,
            click_count: 1,
        };
        assert_eq!(
            tool.frame(&mut pointer, true),
            [Step::Pen(PenEvent::Hover), drag, Step::Pen(touch), press]
        );
        assert_eq!(pointer, Some(at_pointer));

        tool.pending.motion = Some(at(14.0, 24.0));
        tool.frame(&mut pointer, false);
        assert_eq!(
            pointer,
            Some(at(14.0, 24.0)),
            "the end of the lock gives the tip"
        );
    }

    #[test]
    fn a_pen_that_leaves_releases_its_buttons() {
        let mut tool = ToolState::default();
        let mut pointer = None;
        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(1.0, 2.0));
        tool.pending.pressure = Some(1.0);
        tool.frame(&mut pointer, false);

        tool.pending.buttons.push((MouseButton::Right, true));
        let press = Step::Press {
            button: MouseButton::Right,
            position: at(1.0, 2.0),
            click_count: 1,
        };
        assert_eq!(tool.frame(&mut pointer, false), [press]);
        assert_eq!(tool.pressed, Some(MouseButton::Right));

        tool.pending.proximity_out = true;
        let release = |button| Step::Release {
            button,
            position: at(1.0, 2.0),
            click_count: 1,
        };
        assert_eq!(
            tool.frame(&mut pointer, false),
            [
                release(MouseButton::Right),
                Step::Pen(PenEvent::Leave),
                Step::Exit(at(1.0, 2.0)),
                Step::Hover(false),
            ]
        );
        assert!(!tool.near && !tool.down);
        assert_eq!(tool.pressed, None);
    }

    #[test]
    fn a_barrel_click_during_a_stroke_keeps_the_left_button_pressed() {
        let mut tool = ToolState::default();
        let mut pointer = None;
        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(1.0, 2.0));
        tool.pending.down = true;
        tool.pending.pressure = Some(0.5);
        tool.frame(&mut pointer, false);
        let press = |button| Step::Press {
            button,
            position: at(2.0, 2.0),
            click_count: 1,
        };
        let release = |button| Step::Release {
            button,
            position: at(2.0, 2.0),
            click_count: 1,
        };

        tool.pending.motion = Some(at(2.0, 2.0));
        tool.pending.buttons.push((MouseButton::Right, true));
        tool.frame(&mut pointer, false);
        assert_eq!(tool.pressed, Some(MouseButton::Left));

        tool.pending.buttons.push((MouseButton::Right, false));
        tool.pending.pressure = Some(0.75);
        let touch = PenEvent::Touch {
            position: at(2.0, 2.0),
            pressure: 0.75,
        };
        let drag = Step::Move {
            position: at(2.0, 2.0),
            pressed: Some(MouseButton::Left),
        };
        assert_eq!(
            tool.frame(&mut pointer, false),
            [Step::Pen(touch), drag, release(MouseButton::Right)]
        );

        // The barrel button stays pressed after the tip goes up.
        tool.pending.buttons.push((MouseButton::Middle, true));
        tool.pending.up = true;
        assert_eq!(
            tool.frame(&mut pointer, false),
            [
                press(MouseButton::Middle),
                Step::Pen(PenEvent::Hover),
                release(MouseButton::Left),
            ]
        );
        assert_eq!(tool.pressed, Some(MouseButton::Middle));

        tool.pending.down = true;
        tool.frame(&mut pointer, false);
        assert_eq!(tool.held, [MouseButton::Middle, MouseButton::Left]);
        assert_eq!(tool.pressed, Some(MouseButton::Left));

        tool.pending.proximity_out = true;
        assert_eq!(
            tool.frame(&mut pointer, false),
            [
                Step::Pen(PenEvent::Hover),
                release(MouseButton::Left),
                release(MouseButton::Middle),
                Step::Pen(PenEvent::Leave),
                Step::Exit(at(2.0, 2.0)),
                Step::Hover(false),
            ]
        );
        assert_eq!(tool.held, []);
        assert_eq!(tool.pressed, None);
    }

    #[test]
    fn a_tool_gives_the_pen_again_after_the_mouse_moves() {
        let mut tool = ToolState::default();
        let mut pointer = None;
        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(1.0, 2.0));
        tool.frame(&mut pointer, false);

        tool.yielded = true;
        let hover = Step::Move {
            position: at(1.0, 2.0),
            pressed: None,
        };
        assert_eq!(
            tool.frame(&mut pointer, false),
            [Step::Pen(PenEvent::Hover), hover]
        );
        assert_eq!(tool.frame(&mut pointer, false), []);
    }

    #[test]
    fn a_tool_with_no_pressure_axis_touches_at_full_pressure() {
        let mut tool = ToolState::new();
        let mut pointer = None;
        tool.pending.proximity_in = true;
        tool.pending.motion = Some(at(1.0, 2.0));
        tool.pending.down = true;
        let touch = PenEvent::Touch {
            position: at(1.0, 2.0),
            pressure: 1.0,
        };
        assert!(tool.frame(&mut pointer, false).contains(&Step::Pen(touch)));

        tool.reset();
        assert_eq!(tool.pressure, 1.0, "the pressure belongs to the tool");
    }

    #[test]
    fn the_buttons_of_a_tool_are_mouse_buttons() {
        let back = MouseButton::Navigate(gpui::NavigationDirection::Back);
        assert_eq!(tool_button(BTN_STYLUS), Some(MouseButton::Middle));
        assert_eq!(tool_button(BTN_STYLUS2), Some(MouseButton::Right));
        assert_eq!(tool_button(BTN_STYLUS3), Some(back));
        assert_eq!(tool_button(0x110), Some(MouseButton::Left));
        assert_eq!(tool_button(0x111), Some(MouseButton::Right));
        assert_eq!(tool_button(0x112), Some(MouseButton::Middle));
        assert_eq!(tool_button(0x14a), None, "the tip is no button");
    }
}
