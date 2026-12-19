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
    Key { key: Km04Key, down: bool },
    MouseButton { button: Km04MouseButton, down: bool },
    SetAbsolutePosition(i32, i32),
    MoveRelative { dx: i16, dy: i16 },
    Wheel(i32),
}

pub struct Km04Translator {
    screen: DisplayGeometry,
    scroll_remainder: i32,
}

impl Km04Translator {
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
                Ok(vec![Km04Command::SetAbsolutePosition(px, py)])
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
        0x10 => "Q",
        0x11 => "W",
        0x12 => "E",
        0x13 => "R",
        0x14 => "T",
        0x15 => "Y",
        0x16 => "U",
        0x17 => "I",
        0x18 => "O",
        0x19 => "P",
        0x1a => "[",
        0x1b => "]",
        0x1c => "Enter",
        0x1d => "Ctrl",
        0x1e => "A",
        0x1f => "S",
        0x20 => "D",
        0x21 => "F",
        0x22 => "G",
        0x23 => "H",
        0x24 => "J",
        0x25 => "K",
        0x26 => "L",
        0x27 => ";",
        0x28 => "'",
        0x29 => "`",
        0x2a => "Shift",
        0x2b => "\\",
        0x2c => "Z",
        0x2d => "X",
        0x2e => "C",
        0x2f => "V",
        0x30 => "B",
        0x31 => "N",
        0x32 => "M",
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
    faulted: bool,
}

impl<B: Km04Backend> WorkerState<B> {
    fn execute(&mut self, event: &InputEvent, errors: &AtomicU32) -> Result<(), SinkError> {
        let commands = self.translator.translate(event)?;
        for command in &commands {
            if let Err(error) = self.backend.apply(command) {
                self.emergency_release();
                errors.fetch_add(1, Ordering::Relaxed);
                self.faulted = true;
                return Err(error);
            }
        }
        Ok(())
    }

    fn flush_motion(&mut self, errors: &AtomicU32) -> Result<(), SinkError> {
        if let Some(motion) = self.coalescer.take() {
            self.execute(&motion, errors)?;
        }
        Ok(())
    }

    fn release(&mut self, errors: &AtomicU32) -> Result<(), SinkError> {
        self.coalescer.clear();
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
        let _ = self.backend.release_all_key();
        let _ = self.backend.release_all_mouse();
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
                        if let Err(error) = state.flush_motion(&thread_errors) {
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
    fn kind(&self) -> SinkKind {
        SinkKind::Km04
    }

    fn apply(&self, event: &InputEvent) -> Result<ApplyOutcome, SinkError> {
        let mut state = self.state.lock().unwrap();
        if state.faulted {
            return Err(SinkError::RouteFaulted);
        }
        if matches!(
            event,
            InputEvent::MouseAbsolute { .. } | InputEvent::MouseRelative { .. }
        ) {
            state.coalescer.push(event.clone());
            return Ok(ApplyOutcome::Delivered);
        }
        if matches!(event, InputEvent::ReleaseAll) {
            state.release(&self.error_count)?;
            return Ok(ApplyOutcome::Delivered);
        }
        state.flush_motion(&self.error_count)?;
        state.execute(event, &self.error_count)?;
        Ok(ApplyOutcome::Delivered)
    }

    fn release_all(&self) -> Result<(), SinkError> {
        let mut state = self.state.lock().unwrap();
        state.release(&self.error_count)
    }
}
#[cfg(windows)]
pub mod windows;
