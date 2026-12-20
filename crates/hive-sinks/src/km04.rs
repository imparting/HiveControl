use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use hive_protocol::input::{InputEvent, MouseButton};

use crate::{ApplyOutcome, InputSink, SinkError, SinkKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayGeometry {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Km04Key {
    Name(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Km04MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Km04Command {
    Key {
        key: Km04Key,
        down: bool,
    },
    MouseButton {
        button: Km04MouseButton,
        down: bool,
    },
    /// One incremental relative report toward a continuous absolute target.
    StepToward(i32, i32),
    /// Synchronously converge on an absolute target before a discrete event.
    SetAbsolutePosition(i32, i32),
    MoveRelative {
        dx: i16,
        dy: i16,
    },
    Wheel(i32),
}

pub struct Km04Translator {
    screen: DisplayGeometry,
    scroll_remainder: i32,
}

impl Km04Translator {
    pub fn set_screen(&mut self, screen: DisplayGeometry) {
        self.screen = screen;
    }

    pub fn new(screen: DisplayGeometry) -> Self {
        Self {
            screen,
            scroll_remainder: 0,
        }
    }

    pub fn key(&self, scancode: u16) -> Option<Km04Key> {
        key_name(scancode).map(Km04Key::Name)
    }

    pub fn translate(&mut self, event: &InputEvent) -> Result<Vec<Km04Command>, SinkError> {
        match event {
            InputEvent::Key { scancode, down, .. } => {
                let key = self
                    .key(*scancode)
                    .ok_or(SinkError::Unsupported("unmapped keyboard key"))?;
                Ok(vec![Km04Command::Key { key, down: *down }])
            }
            InputEvent::MouseButton {
                button,
                down,
                at_current,
                x,
                y,
            } => {
                let mut commands = Vec::with_capacity(2);
                if !at_current {
                    let (px, py) = self.pixels(*x, *y);
                    commands.push(Km04Command::SetAbsolutePosition(px, py));
                }
                commands.push(Km04Command::MouseButton {
                    button: mouse_button(*button),
                    down: *down,
                });
                Ok(commands)
            }
            InputEvent::Scroll { dx, dy } => {
                if *dx != 0 {
                    return Err(SinkError::Unsupported("horizontal wheel"));
                }
                self.scroll_remainder += i32::from(*dy);
                let notches = self.scroll_remainder / 120;
                self.scroll_remainder -= notches * 120;
                Ok(split_scalar(notches, 127)
                    .into_iter()
                    .map(|value| Km04Command::Wheel(i32::from(value)))
                    .collect())
            }
            InputEvent::MouseAbsolute { x, y } => {
                let (px, py) = self.pixels(*x, *y);
                Ok(vec![Km04Command::StepToward(px, py)])
            }
            InputEvent::MouseRelative { dx, dy } => Ok(split_relative(*dx, *dy)),
            InputEvent::ReleaseAll => Ok(Vec::new()),
        }
    }

    fn pixels(&self, x: u16, y: u16) -> (i32, i32) {
        let width = self.screen.width.saturating_sub(1).max(1) as u64;
        let height = self.screen.height.saturating_sub(1).max(1) as u64;
        let px = (u64::from(x) * width + 32_767) / 65_535;
        let py = (u64::from(y) * height + 32_767) / 65_535;
        (px as i32, py as i32)
    }
}

fn split_relative(dx: i16, dy: i16) -> Vec<Km04Command> {
    let mut rx = i32::from(dx);
    let mut ry = i32::from(dy);
    let steps = ((rx.abs() + 126) / 127).max((ry.abs() + 126) / 127);
    if steps == 0 {
        return vec![Km04Command::MoveRelative { dx: 0, dy: 0 }];
    }
    let mut commands = Vec::with_capacity(steps as usize);
    for _ in 0..steps {
        let sx = rx.clamp(-127, 127) as i16;
        let sy = ry.clamp(-127, 127) as i16;
        commands.push(Km04Command::MoveRelative { dx: sx, dy: sy });
        rx -= i32::from(sx);
        ry -= i32::from(sy);
    }
    commands
}

fn split_scalar(mut value: i32, max: i32) -> Vec<i16> {
    let mut chunks = Vec::new();
    while value != 0 {
        let chunk = value.clamp(-max, max) as i16;
        chunks.push(chunk);
        value -= i32::from(chunk);
    }
    chunks
}

fn mouse_button(button: MouseButton) -> Km04MouseButton {
    match button {
        MouseButton::Left => Km04MouseButton::Left,
        MouseButton::Right => Km04MouseButton::Right,
        MouseButton::Middle => Km04MouseButton::Middle,
        MouseButton::X1 => Km04MouseButton::X1,
        MouseButton::X2 => Km04MouseButton::X2,
    }
}

fn key_name(scancode: u16) -> Option<&'static str> {
    let name = match scancode {
        0x01 => "Esc",
        0x02 => "1",
        0x03 => "2",
        0x04 => "3",
        0x05 => "4",
        0x06 => "5",
        0x07 => "6",
        0x08 => "7",
        0x09 => "8",
        0x0a => "9",
        0x0b => "0",
        0x0c => "-",
        0x0d => "=",
        0x0e => "BackSpace",
        0x0f => "Tab",
        0x10 => "q",
        0x11 => "w",
        0x12 => "e",
        0x13 => "r",
        0x14 => "t",
        0x15 => "y",
        0x16 => "u",
        0x17 => "i",
        0x18 => "o",
        0x19 => "p",
        0x1a => "[",
        0x1b => "]",
        0x1c => "Enter",
        0x1d => "Ctrl",
        0x1e => "a",
        0x1f => "s",
        0x20 => "d",
        0x21 => "f",
        0x22 => "g",
        0x23 => "h",
        0x24 => "j",
        0x25 => "k",
        0x26 => "l",
        0x27 => ";",
        0x28 => "'",
        0x29 => "`",
        0x2a => "Shift",
        0x2b => "\\",
        0x2c => "z",
        0x2d => "x",
        0x2e => "c",
        0x2f => "v",
        0x30 => "b",
        0x31 => "n",
        0x32 => "m",
        0x33 => ",",
        0x34 => ".",
        0x35 => "/",
        0x36 => "RShift",
        0x37 => "NumMul",
        0x38 => "Alt",
        0x39 => "Space",
        0x3a => "CapsLock",
        0x3b => "F1",
        0x3c => "F2",
        0x3d => "F3",
        0x3e => "F4",
        0x3f => "F5",
        0x40 => "F6",
        0x41 => "F7",
        0x42 => "F8",
        0x43 => "F9",
        0x44 => "F10",
        0x45 => "NumLock",
        0x46 => "ScrollLock",
        0x47 => "Num7",
        0x48 => "Num8",
        0x49 => "Num9",
        0x4a => "NumDec",
        0x4b => "Num4",
        0x4c => "Num5",
        0x4d => "Num6",
        0x4e => "NumAdd",
        0x4f => "Num1",
        0x50 => "Num2",
        0x51 => "Num3",
        0x52 => "Num0",
        0x53 => "NumDot",
        0x57 => "F11",
        0x58 => "F12",
        0xe01c => "NumEnter",
        0xe01d => "RCtrl",
        0xe035 => "NumDiv",
        0xe036 => "RShift",
        0xe037 => "PrintScreen",
        0xe038 => "RAlt",
        0xe047 => "Home",
        0xe048 => "Up",
        0xe049 => "PageUp",
        0xe04b => "Left",
        0xe04d => "Right",
        0xe04f => "End",
        0xe050 => "Down",
        0xe051 => "PageDown",
        0xe052 => "Insert",
        0xe053 => "Delete",
        0xe05b => "Win",
        0xe05c => "RGUI",
        0xe11d => "Pause",
        _ => return None,
    };
    Some(name)
}

pub trait Km04Backend: Send {
    fn apply(&mut self, command: &Km04Command) -> Result<(), SinkError>;

    /// Advances a persistent continuous absolute target by at most one report.
    ///
    /// Returns `true` once the cursor is within the backend's tolerance of the
    /// target, allowing the worker to stop polling until a new target arrives.
    /// Backends without a feedback implementation treat the single command as
    /// complete.
    fn step_toward(&mut self, x: i32, y: i32) -> Result<bool, SinkError> {
        self.apply(&Km04Command::StepToward(x, y))?;
        Ok(true)
    }

    fn release_all_key(&mut self) -> Result<(), SinkError>;
    fn release_all_mouse(&mut self) -> Result<(), SinkError>;
}

pub struct FakeKm04Backend {
    records: std::sync::Arc<Mutex<Vec<String>>>,
    fail_next: Mutex<Option<Km04Command>>,
}

impl FakeKm04Backend {
    pub fn new() -> Self {
        Self {
            records: std::sync::Arc::new(Mutex::new(Vec::new())),
            fail_next: Mutex::new(None),
        }
    }

    pub fn records(&self) -> std::sync::Arc<Mutex<Vec<String>>> {
        self.records.clone()
    }

    pub fn fail_next(&self, command: Km04Command) {
        *self.fail_next.lock().unwrap() = Some(command);
    }
}

impl Default for FakeKm04Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl Km04Backend for FakeKm04Backend {
    fn apply(&mut self, command: &Km04Command) -> Result<(), SinkError> {
        let mut fail_next = self.fail_next.lock().unwrap();
        if fail_next.as_ref() == Some(command) {
            *fail_next = None;
            return Err(SinkError::Backend("simulated KM04 call failure".into()));
        }
        self.records.lock().unwrap().push(format!("{command:?}"));
        Ok(())
    }

    fn release_all_key(&mut self) -> Result<(), SinkError> {
        self.records.lock().unwrap().push("release_all_key".into());
        Ok(())
    }

    fn release_all_mouse(&mut self) -> Result<(), SinkError> {
        self.records
            .lock()
            .unwrap()
            .push("release_all_mouse".into());
        Ok(())
    }
}

#[derive(Default)]
pub struct MotionCoalescer {
    pending: Option<InputEvent>,
}

impl MotionCoalescer {
    pub fn push(&mut self, event: InputEvent) {
        match event {
            InputEvent::MouseAbsolute { .. } => self.pending = Some(event),
            InputEvent::MouseRelative { dx, dy } => {
                if let Some(InputEvent::MouseRelative {
                    dx: old_dx,
                    dy: old_dy,
                }) = self.pending
                {
                    self.pending = Some(InputEvent::MouseRelative {
                        dx: old_dx.saturating_add(dx),
                        dy: old_dy.saturating_add(dy),
                    });
                } else {
                    self.pending = Some(InputEvent::MouseRelative { dx, dy });
                }
            }
            _ => {}
        }
    }

    pub fn take(&mut self) -> Option<InputEvent> {
        self.pending.take()
    }

    pub fn clear(&mut self) {
        self.pending = None;
    }
}

struct WorkerState<B: Km04Backend> {
    backend: B,
    translator: Km04Translator,
    coalescer: MotionCoalescer,
    absolute_target: Option<(i32, i32)>,
    faulted: bool,
}

impl<B: Km04Backend> WorkerState<B> {
    fn apply_command(
        &mut self,
        command: &Km04Command,
        errors: &AtomicU32,
    ) -> Result<(), SinkError> {
        if let Err(error) = self.backend.apply(command) {
            self.emergency_release();
            errors.fetch_add(1, Ordering::Relaxed);
            self.faulted = true;
            return Err(error);
        }
        Ok(())
    }

    fn execute(
        &mut self,
        event: &InputEvent,
        errors: &AtomicU32,
    ) -> Result<ApplyOutcome, SinkError> {
        let commands = match self.translator.translate(event) {
            Ok(commands) => commands,
            Err(SinkError::Unsupported(_)) => {
                // The KM04 SDK has no horizontal wheel, and its fixed key table
                // does not cover every PC scancode. Treat those capability
                // gaps as dropped events rather than hardware failures.
                return Ok(ApplyOutcome::DroppedUnsupported);
            }
            Err(error) => return Err(error),
        };
        for command in &commands {
            self.apply_command(command, errors)?;
        }
        Ok(ApplyOutcome::Delivered)
    }

    fn flush_relative_motion(&mut self, errors: &AtomicU32) -> Result<(), SinkError> {
        if let Some(motion) = self.coalescer.take() {
            match motion {
                InputEvent::MouseRelative { .. } => {
                    let _ = self.execute(&motion, errors)?;
                }
                InputEvent::MouseAbsolute { x, y } => {
                    let (px, py) = self.translator.pixels(x, y);
                    self.absolute_target = Some((px, py));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn tick_motion(&mut self, errors: &AtomicU32) -> Result<(), SinkError> {
        self.flush_relative_motion(errors)?;
        if let Some((x, y)) = self.absolute_target {
            match self.backend.step_toward(x, y) {
                Ok(true) => self.absolute_target = None,
                Ok(false) => {}
                Err(error) => {
                    self.emergency_release();
                    errors.fetch_add(1, Ordering::Relaxed);
                    self.faulted = true;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn release(&mut self, errors: &AtomicU32) -> Result<(), SinkError> {
        self.coalescer.clear();
        self.absolute_target = None;
        let keys = self.backend.release_all_key();
        let mouse = self.backend.release_all_mouse();
        match (keys, mouse) {
            (Ok(()), Ok(())) => {
                self.faulted = false;
                Ok(())
            }
            _ => {
                errors.fetch_add(1, Ordering::Relaxed);
                self.faulted = true;
                Err(SinkError::ReleaseFailed)
            }
        }
    }

    fn emergency_release(&mut self) {
        self.coalescer.clear();
        self.absolute_target = None;
        let _ = self.backend.release_all_key();
        let _ = self.backend.release_all_mouse();
    }

    fn apply_event(
        &mut self,
        event: &InputEvent,
        errors: &AtomicU32,
    ) -> Result<ApplyOutcome, SinkError> {
        if self.faulted {
            return Err(SinkError::RouteFaulted);
        }
        match event {
            InputEvent::MouseAbsolute { x, y } => {
                let (px, py) = self.translator.pixels(*x, *y);
                self.coalescer.clear();
                self.absolute_target = Some((px, py));
                Ok(ApplyOutcome::Delivered)
            }
            InputEvent::MouseRelative { .. } => {
                self.absolute_target = None;
                self.coalescer.push(event.clone());
                Ok(ApplyOutcome::Delivered)
            }
            InputEvent::ReleaseAll => {
                self.release(errors)?;
                Ok(ApplyOutcome::Delivered)
            }
            InputEvent::Key { .. } => {
                // Key events do not depend on the cursor; do not make them wait
                // for a pending absolute target to finish settling.
                self.execute(event, errors)
            }
            InputEvent::MouseButton { at_current, .. } => {
                if *at_current {
                    self.absolute_target = None;
                    self.flush_relative_motion(errors)?;
                } else {
                    // The click carries authoritative coordinates and supersedes
                    // any stale pending absolute motion.
                    self.absolute_target = None;
                    self.coalescer.clear();
                }
                self.execute(event, errors)
            }
            InputEvent::Scroll { .. } => {
                // Wheel input targets the window under the cursor, so finish the
                // pending cursor position before dispatching the wheel.
                if let Some((x, y)) = self.absolute_target.take() {
                    self.apply_command(&Km04Command::SetAbsolutePosition(x, y), errors)?;
                }
                self.flush_relative_motion(errors)?;
                self.execute(event, errors)
            }
        }
    }
}

pub struct Km04Sink<B: Km04Backend + 'static> {
    state: Arc<Mutex<WorkerState<B>>>,
    error_count: Arc<AtomicU32>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl<B: Km04Backend + 'static> Km04Sink<B> {
    pub fn new(backend: B, screen: DisplayGeometry) -> Self {
        hive_protocol::timing::ensure_high_resolution_timer();
        let state = Arc::new(Mutex::new(WorkerState {
            backend,
            translator: Km04Translator::new(screen),
            coalescer: MotionCoalescer::default(),
            absolute_target: None,
            faulted: false,
        }));
        let error_count = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_errors = Arc::clone(&error_count);
        let thread_stop = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("km04-motion".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(8));
                    let mut state = thread_state.lock().unwrap();
                    if !state.faulted {
                        if let Err(error) = state.tick_motion(&thread_errors) {
                            state.faulted = true;
                            let _ = error;
                        }
                    }
                }
            })
            .ok();
        Self {
            state,
            error_count,
            stop,
            worker,
        }
    }

    pub fn error_count(&self) -> u32 {
        self.error_count.load(Ordering::Relaxed)
    }

    pub fn set_display_geometry(&self, width: u32, height: u32) {
        self.state
            .lock()
            .unwrap()
            .translator
            .set_screen(DisplayGeometry {
                width: width.max(1),
                height: height.max(1),
            });
    }
}

impl<B: Km04Backend + 'static> Drop for Km04Sink<B> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let mut state = self.state.lock().unwrap();
        let _ = state.release(&self.error_count);
    }
}

impl<B: Km04Backend + 'static> InputSink for Km04Sink<B> {
    fn set_display_geometry(&self, _origin_x: i32, _origin_y: i32, width: u32, height: u32) {
        Km04Sink::set_display_geometry(self, width, height)
    }

    fn kind(&self) -> SinkKind {
        SinkKind::Km04
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        let mut state = self.state.lock().unwrap();
        state.apply_event(event, &self.error_count)
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        state.release(&self.error_count)
    }
}
#[cfg(windows)]
pub mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU32;

    struct TestBackend {
        commands: Vec<Km04Command>,
        steps: Vec<(i32, i32)>,
        step_results: VecDeque<bool>,
        release_keys: usize,
        release_mice: usize,
        fail_step: bool,
    }

    impl TestBackend {
        fn new(step_results: &[bool]) -> Self {
            Self {
                commands: Vec::new(),
                steps: Vec::new(),
                step_results: step_results.iter().copied().collect(),
                release_keys: 0,
                release_mice: 0,
                fail_step: false,
            }
        }

        fn with_failing_step() -> Self {
            let mut backend = Self::new(&[]);
            backend.fail_step = true;
            backend
        }
    }

    impl Km04Backend for TestBackend {
        fn apply(&mut self, command: &Km04Command) -> Result<(), SinkError> {
            self.commands.push(command.clone());
            Ok(())
        }

        fn step_toward(&mut self, x: i32, y: i32) -> Result<bool, SinkError> {
            self.steps.push((x, y));
            if self.fail_step {
                return Err(SinkError::Backend("simulated step failure".into()));
            }
            Ok(self.step_results.pop_front().unwrap_or(true))
        }

        fn release_all_key(&mut self) -> Result<(), SinkError> {
            self.release_keys += 1;
            Ok(())
        }

        fn release_all_mouse(&mut self) -> Result<(), SinkError> {
            self.release_mice += 1;
            Ok(())
        }
    }

    fn screen() -> DisplayGeometry {
        DisplayGeometry {
            width: 1920,
            height: 1080,
        }
    }

    fn worker(backend: TestBackend) -> WorkerState<TestBackend> {
        WorkerState {
            backend,
            translator: Km04Translator::new(screen()),
            coalescer: MotionCoalescer::default(),
            absolute_target: None,
            faulted: false,
        }
    }

    #[test]
    fn translator_pixels_follow_display_geometry_updates() {
        let mut translator = Km04Translator::new(screen());
        assert_eq!(translator.pixels(65535, 65535), (1919, 1079));
        translator.set_screen(DisplayGeometry {
            width: 1280,
            height: 720,
        });
        assert_eq!(translator.pixels(65535, 65535), (1279, 719));
        assert_eq!(translator.pixels(0, 0), (0, 0));
    }

    #[test]
    fn worker_steps_continuous_absolute_target_until_reached() {
        let mut state = worker(TestBackend::new(&[false, true]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        assert_eq!(state.absolute_target, Some((1919, 0)));

        state.tick_motion(&errors).unwrap();
        assert_eq!(state.absolute_target, Some((1919, 0)));
        assert_eq!(state.backend.steps, vec![(1919, 0)]);

        state.tick_motion(&errors).unwrap();
        assert_eq!(state.absolute_target, None);
        assert_eq!(state.backend.steps, vec![(1919, 0), (1919, 0)]);

        state.tick_motion(&errors).unwrap();
        assert_eq!(state.backend.steps.len(), 2);
    }

    #[test]
    fn absolute_target_is_latest_wins_and_relative_motion_cancels_it() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: 0, y: 0 }, &errors)
            .unwrap();
        assert_eq!(state.absolute_target, Some((0, 0)));

        state
            .apply_event(
                &InputEvent::MouseAbsolute {
                    x: u16::MAX,
                    y: u16::MAX,
                },
                &errors,
            )
            .unwrap();
        assert_eq!(state.absolute_target, Some((1919, 1079)));

        state
            .apply_event(&InputEvent::MouseRelative { dx: 300, dy: -200 }, &errors)
            .unwrap();
        assert_eq!(state.absolute_target, None);

        state.tick_motion(&errors).unwrap();
        assert_eq!(
            state.backend.commands,
            vec![
                Km04Command::MoveRelative { dx: 127, dy: -127 },
                Km04Command::MoveRelative { dx: 127, dy: -73 },
                Km04Command::MoveRelative { dx: 46, dy: 0 },
            ]
        );
        assert!(state.backend.steps.is_empty());
    }

    #[test]
    fn key_events_do_not_wait_for_pending_absolute_motion() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        state
            .apply_event(
                &InputEvent::Key {
                    scancode: 0x1e,
                    down: true,
                    repeat: false,
                },
                &errors,
            )
            .unwrap();

        assert_eq!(
            state.backend.commands,
            vec![Km04Command::Key {
                key: Km04Key::Name("a"),
                down: true
            }]
        );
        assert_eq!(state.absolute_target, Some((1919, 0)));
        assert!(state.backend.steps.is_empty());
    }

    #[test]
    fn mouse_click_with_coordinates_discards_stale_motion_and_snaps_first() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        state
            .apply_event(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                    at_current: false,
                    x: 0x8000,
                    y: 0x4000,
                },
                &errors,
            )
            .unwrap();

        assert_eq!(state.absolute_target, None);
        assert_eq!(
            state.backend.commands,
            vec![
                Km04Command::SetAbsolutePosition(960, 270),
                Km04Command::MouseButton {
                    button: Km04MouseButton::Left,
                    down: true
                },
            ]
        );
        assert!(state.backend.steps.is_empty());
    }

    #[test]
    fn mouse_click_at_current_flushes_relative_motion_before_press() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        state
            .apply_event(&InputEvent::MouseRelative { dx: 300, dy: -200 }, &errors)
            .unwrap();
        state
            .apply_event(
                &InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                    at_current: true,
                    x: 0,
                    y: 0,
                },
                &errors,
            )
            .unwrap();

        assert_eq!(state.absolute_target, None);
        assert_eq!(
            state.backend.commands,
            vec![
                Km04Command::MoveRelative { dx: 127, dy: -127 },
                Km04Command::MoveRelative { dx: 127, dy: -73 },
                Km04Command::MoveRelative { dx: 46, dy: 0 },
                Km04Command::MouseButton {
                    button: Km04MouseButton::Left,
                    down: true
                },
            ]
        );
    }

    #[test]
    fn scroll_snaps_pending_absolute_target_before_wheel() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        state
            .apply_event(&InputEvent::Scroll { dx: 0, dy: 120 }, &errors)
            .unwrap();

        assert_eq!(state.absolute_target, None);
        assert_eq!(
            state.backend.commands,
            vec![
                Km04Command::SetAbsolutePosition(1919, 0),
                Km04Command::Wheel(1),
            ]
        );
    }

    #[test]
    fn unsupported_capability_gaps_do_not_fault_the_km04_worker() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);

        assert_eq!(
            state
                .apply_event(&InputEvent::Scroll { dx: 120, dy: 0 }, &errors)
                .unwrap(),
            ApplyOutcome::DroppedUnsupported
        );
        assert!(!state.faulted);
        assert_eq!(errors.load(Ordering::Relaxed), 0);

        assert_eq!(
            state
                .apply_event(
                    &InputEvent::Key {
                        scancode: 0xff00,
                        down: true,
                        repeat: false,
                    },
                    &errors,
                )
                .unwrap(),
            ApplyOutcome::DroppedUnsupported
        );
        assert!(!state.faulted);
        assert_eq!(errors.load(Ordering::Relaxed), 0);

        assert_eq!(
            state
                .apply_event(
                    &InputEvent::Key {
                        scancode: 0x1e,
                        down: true,
                        repeat: false,
                    },
                    &errors,
                )
                .unwrap(),
            ApplyOutcome::Delivered
        );
        assert_eq!(
            state.backend.commands,
            vec![Km04Command::Key {
                key: Km04Key::Name("a"),
                down: true
            }]
        );
    }

    #[test]
    fn release_all_clears_motion_and_releases_backend() {
        let mut state = worker(TestBackend::new(&[]));
        let errors = AtomicU32::new(0);
        state.absolute_target = Some((100, 200));
        state
            .coalescer
            .push(InputEvent::MouseRelative { dx: 5, dy: 6 });

        state.apply_event(&InputEvent::ReleaseAll, &errors).unwrap();

        assert_eq!(state.backend.release_keys, 1);
        assert_eq!(state.backend.release_mice, 1);
        assert_eq!(state.absolute_target, None);
        assert_eq!(state.coalescer.take(), None);

        state.tick_motion(&errors).unwrap();
        assert!(state.backend.steps.is_empty());
    }

    #[test]
    fn failed_motion_step_emergency_releases_and_faults_sink() {
        let mut state = worker(TestBackend::with_failing_step());
        let errors = AtomicU32::new(0);

        state
            .apply_event(&InputEvent::MouseAbsolute { x: u16::MAX, y: 0 }, &errors)
            .unwrap();
        assert!(state.tick_motion(&errors).is_err());

        assert_eq!(errors.load(Ordering::Relaxed), 1);
        assert!(state.faulted);
        assert_eq!(state.absolute_target, None);
        assert_eq!(state.backend.release_keys, 1);
        assert_eq!(state.backend.release_mice, 1);
        assert_eq!(
            state.apply_event(&InputEvent::ReleaseAll, &errors),
            Err(SinkError::RouteFaulted)
        );
    }
}
