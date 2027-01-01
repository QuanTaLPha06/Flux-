use anyhow::Result;
use std::process::{Child, Command};

pub struct OverlayProcessController {
    child: Option<Child>,
}

impl OverlayProcessController {
    pub fn new() -> Self {
        Self { child: None }
    }

    pub fn toggle(&mut self) -> Result<()> {
        if let Some(ref mut c) = self.child {
            if c.try_wait()?.is_none() {
                let _ = c.kill();
                let _ = c.wait();
                self.child = None;
                return Ok(());
            }
            self.child = None;
        }

        let mut exe_path = std::env::current_exe()?;
        exe_path.set_file_name("flux-overlay.exe");
        if exe_path.exists() {
            println!("[flux-overlay] Spawning slim bar: {}", exe_path.display());
            self.child = Some(Command::new(&exe_path).arg("--slim").spawn()?);
        } else {
            eprintln!("[flux-overlay] Missing binary: {}", exe_path.display());
        }
        Ok(())
    }

    pub fn open_studio() -> Result<()> {
        let mut exe_path = std::env::current_exe()?;
        exe_path.set_file_name("flux-overlay.exe");
        if exe_path.exists() {
            let _ = Command::new(&exe_path).spawn()?;
        }
        Ok(())
    }

    pub fn kill_if_running(&mut self) {
        if let Some(ref mut c) = self.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.child = None;
    }
}
