//! 命令面板与快捷键。
use iced::Task;
use crate::{App, Message};

impl App {
    /// 键位命令：命令行候选、快捷键录制与恢复默认。
    pub(crate) fn handle_commands(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::KeyCommand { key, mods } => self.on_key_command(key, mods),
            Message::ShortcutRecord(id) => {
                self.shortcut_recording = Some(id);
                Task::none()
            }
            Message::ShortcutReset(id) => {
                self.global.command_shortcuts.remove(id.key());
                self.save_global_now();
                Task::none()
            }
            _ => Task::none(),
        }
    }


}
