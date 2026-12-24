pub(crate) mod app_icon;
#[cfg(target_os = "linux")]
pub(crate) mod linux_prompt;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub(crate) mod notifications;
#[cfg(windows)]
pub(crate) mod windows_hover;
