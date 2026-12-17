pub mod files;
pub mod imaging;
pub mod pdf;
pub mod preview;
pub mod search;
pub mod terminal;

use crate::plugin::Registry;

/// Registers the built-in views. Third-party views register the same way.
pub fn register_builtin(reg: &mut Registry, default_shell: Option<String>) {
    reg.register(Box::new(files::FilesFactory));
    reg.register(Box::new(preview::PreviewFactory));
    reg.register(Box::new(search::SearchFactory));
    reg.register(Box::new(terminal::TerminalFactory {
        shells: terminal::detect_shells(),
        default_shell,
    }));
}
