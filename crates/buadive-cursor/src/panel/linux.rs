use anyhow::Result;
use parking_lot::Mutex;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};
use tiny_skia::Pixmap;

static ESC: AtomicBool = AtomicBool::new(false);
pub fn escape_down() -> bool {
    ESC.load(Ordering::Acquire)
}
pub(crate) fn pump_messages() {}
pub(crate) fn monitor_at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    let (l, t, w, h) = crate::screenshot::display_at(x, y)?;
    Some((l, t, l + w, t + h))
}
pub struct Panel {
    child: Mutex<Child>,
    reg_id: u64,
    interactive: bool,
}
impl Panel {
    pub fn new(_class: &str, title: &str) -> Result<Self> {
        Self::spawn(title, false, |_| {})
    }
    pub fn spawn(
        title: &str,
        interactive: bool,
        on_event: impl Fn(&str) + Send + 'static,
    ) -> Result<Self> {
        let mut child = buadive_core::linux::python(include_str!("panel.py"))
            .arg(title)
            .arg(if interactive { "notch" } else { "overlay" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                match line.as_str() {
                    "escape" => ESC.store(true, Ordering::Release),
                    "release" => ESC.store(false, Ordering::Release),
                    s => on_event(s),
                }
            }
        });
        let reg_id = crate::input::register_own_window(
            title, crate::input::OwnWindowRect::from_xywh(0, 0, 16, 16), interactive);
        crate::input::set_own_window_visible(reg_id, false);
        Ok(Self { child: Mutex::new(child), reg_id, interactive })
    }
    pub fn present(&self, x: i32, y: i32, p: &Pixmap, opacity: f32) {
        // Registry rect mirrors panel.py placement: overlay at
        // (x, y); interactive notch centred on the primary monitor
        // whatever x present() was given. Monitor bounds are a
        // worker call, cached briefly (present runs per frame).
        let (w, h) = (p.width() as i32, p.height() as i32);
        let rect = if self.interactive {
            static PRIMARY: Mutex<Option<(std::time::Instant, (i32, i32, i32, i32))>> =
                Mutex::new(None);
            let mut cache = PRIMARY.lock();
            if cache.as_ref().is_none_or(|(at, _)| at.elapsed() > std::time::Duration::from_secs(5)) {
                *cache = Some((std::time::Instant::now(),
                    crate::screenshot::display_at(0, 0).unwrap_or((0, 0, w, h))));
            }
            let (l, t, sw, _sh) = cache.as_ref().unwrap().1;
            crate::input::OwnWindowRect::from_xywh(l + (sw - w) / 2, t + y, w, h)
        } else {
            crate::input::OwnWindowRect::from_xywh(x, y, w, h)
        };
        crate::input::update_own_window_rect(self.reg_id, rect);
        if let Some(pipe) = self.child.lock().stdin.as_mut() {
            let _ = writeln!(pipe, "{x} {y} {} {} {opacity}", p.width(), p.height())
                .and_then(|_| pipe.write_all(p.data()));
        }
    }
    pub fn set_visible(&self, visible: bool) {
        crate::input::set_own_window_visible(self.reg_id, visible);
        if !visible {
            if let Some(pipe) = self.child.lock().stdin.as_mut() {
                let _ = writeln!(pipe, "hide");
            }
        }
    }
    pub fn raise(&self) {} // All surfaces use the overlay layer or keep-above.
}
impl Drop for Panel {
    fn drop(&mut self) {
        crate::input::unregister_own_window(self.reg_id);
        let c = self.child.get_mut();
        let _ = c.kill();
        let _ = c.wait();
    }
}
pub(crate) fn main_scale() -> f32 {
    1.0
}
impl Panel {
    pub fn present_scaled(&self, x: i32, y: i32, p: &Pixmap, _scale: f32, opacity: f32) {
        self.present(x, y, p, opacity);
    }
}
