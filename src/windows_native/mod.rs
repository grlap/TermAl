// Native Windows code of the host. The crate root declares this module under
// cfg(windows), so none of it is compiled on another platform.
//
// - launch: the native launch for finite reads and terminal commands, with
//   its child launch/capture_job.rs (capture-only completion custody)
// - folder_picker: the native project-folder selection that paths.rs calls;
//   it owns its COM apartment and dialog lifetime and its platform tests
//
// The children were src/windows_launch.rs, src/windows_capture_job.rs and
// src/windows_folder_picker.rs. The `tests` module of launch stays in
// src/tests/windows_launch.rs.

mod folder_picker;
mod launch;

pub(crate) use folder_picker::pick as pick_folder;
pub(crate) use launch::{
    CaptureJob, ContainmentStatus, LaunchSpec, WindowsChild, prepare, prepare_with_lock_timing,
    resolve_program_path,
};
