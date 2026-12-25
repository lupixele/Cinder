//! Runtime dynamic loader for the user-installed **NVIDIA Audio Effects SDK** (`NVAudioEffects.dll`).
//!
//! No proprietary NVIDIA binaries or models are bundled with this application. When the user has
//! installed the official NVIDIA Broadcast Audio Effects Redistributable (or Maxine AFX SDK) on
//! Windows with an RTX GPU, [`NvidiaDenoiser`] loads `NVAudioEffects.dll` and `denoiser_48k.trtpkg`
//! dynamically at runtime.

use std::path::{Path, PathBuf};

#[cfg(windows)]
mod imp {
    use std::collections::VecDeque;
    use std::ffi::{CString, c_char, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LoadLibraryExW,
    };
    use windows::core::{PCSTR, PCWSTR};

    const NVAFX_STATUS_SUCCESS: i32 = 0;
    const NVAFX_EFFECT_DENOISER: &[u8] = b"denoiser\0";
    const NVAFX_PARAM_MODEL_PATH: &[u8] = b"model_path\0";
    const NVAFX_PARAM_INPUT_SAMPLE_RATE: &[u8] = b"input_sample_rate\0";
    const NVAFX_PARAM_OUTPUT_SAMPLE_RATE: &[u8] = b"output_sample_rate\0";
    const NVAFX_PARAM_INTENSITY_RATIO: &[u8] = b"intensity_ratio\0";
    const NVAFX_PARAM_NUM_SAMPLES_PER_FRAME: &[u8] = b"num_samples_per_frame\0";

    type NvAfxHandle = *mut c_void;
    type FnCreateEffect = unsafe extern "C" fn(*const c_char, *mut NvAfxHandle) -> i32;
    type FnDestroyEffect = unsafe extern "C" fn(NvAfxHandle) -> i32;
    type FnSetString = unsafe extern "C" fn(NvAfxHandle, *const c_char, *const c_char) -> i32;
    type FnSetU32 = unsafe extern "C" fn(NvAfxHandle, *const c_char, u32) -> i32;
    type FnSetFloat = unsafe extern "C" fn(NvAfxHandle, *const c_char, f32) -> i32;
    type FnGetU32 = unsafe extern "C" fn(NvAfxHandle, *const c_char, *mut u32) -> i32;
    type FnLoad = unsafe extern "C" fn(NvAfxHandle) -> i32;
    type FnRun =
        unsafe extern "C" fn(NvAfxHandle, *const *const f32, *const *mut f32, u32, u32) -> i32;

    struct Api {
        _module: HMODULE,
        create_effect: FnCreateEffect,
        destroy_effect: FnDestroyEffect,
        set_string: FnSetString,
        set_u32: Option<FnSetU32>,
        set_float: Option<FnSetFloat>,
        get_u32: Option<FnGetU32>,
        load: FnLoad,
        run: FnRun,
    }

    impl Drop for Api {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self._module);
            }
        }
    }

    pub struct NvidiaDenoiser {
        handle: NvAfxHandle,
        // Dropped after `handle` is destroyed.
        api: Api,
        frame_size: usize,
        in_fifo: VecDeque<f32>,
        out_fifo: VecDeque<f32>,
        scratch_in: Vec<f32>,
        scratch_out: Vec<f32>,
    }

    // SAFETY: `handle` and `api` are exclusively owned by this struct and only accessed via `&mut self`.
    unsafe impl Send for NvidiaDenoiser {}

    impl Drop for NvidiaDenoiser {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = (self.api.destroy_effect)(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    fn candidate_roots() -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for var in ["NVAFX_SDK_DIR", "AFX_SDK_ROOT"] {
            if let Some(value) = std::env::var_os(var) {
                let path = PathBuf::from(value);
                if !path.as_os_str().is_empty() {
                    roots.push(path);
                }
            }
        }
        if let Some(prog) = std::env::var_os("ProgramW6432") {
            let base = PathBuf::from(prog).join("NVIDIA Corporation");
            roots.push(base.join("NVIDIA Audio Effects SDK"));
            roots.push(base.join("NVIDIA Broadcast"));
        }
        let default_base = PathBuf::from(r"C:\Program Files\NVIDIA Corporation");
        roots.push(default_base.join("NVIDIA Audio Effects SDK"));
        roots.push(default_base.join("NVIDIA Broadcast"));
        roots
    }

    fn find_dll_in(root: &Path) -> Option<PathBuf> {
        for rel in [
            "NVAudioEffects.dll",
            r"bin\x64\NVAudioEffects.dll",
            r"bin\NVAudioEffects.dll",
        ] {
            let path = root.join(rel);
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    fn find_model_recursive(dir: &Path, filename: &str, depth: usize) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename))
                {
                    return Some(path);
                }
            } else if path.is_dir() {
                subdirs.push(path);
            }
        }
        for sub in subdirs {
            if let Some(found) = find_model_recursive(&sub, filename, depth - 1) {
                return Some(found);
            }
        }
        None
    }

    fn find_model_in(root: &Path, sample_rate: u32) -> Option<PathBuf> {
        let filename = if sample_rate == 16_000 {
            "denoiser_16k.trtpkg"
        } else {
            "denoiser_48k.trtpkg"
        };
        let known = [
            format!(r"models\{filename}"),
            format!(r"models\sm_89\{filename}"),
            format!(r"models\sm_86\{filename}"),
            format!(r"models\sm_90\{filename}"),
            format!(r"models\sm_120\{filename}"),
            format!(r"models\sm_75\{filename}"),
            format!(r"features\denoiser\models\{filename}"),
            format!(r"features\nvafxdenoiser\models\{filename}"),
        ];
        for rel in known {
            let path = root.join(rel);
            if path.is_file() {
                return Some(path);
            }
        }
        find_model_recursive(root, filename, 4)
    }

    pub fn find_sdk_and_model(sample_rate: u32) -> Option<(PathBuf, PathBuf, PathBuf)> {
        for root in candidate_roots() {
            if !root.is_dir() {
                continue;
            }
            if let (Some(dll), Some(model)) = (find_dll_in(&root), find_model_in(&root, sample_rate))
            {
                return Some((root, dll, model));
            }
        }
        None
    }

    pub fn nvidia_afx_sdk_path() -> Option<PathBuf> {
        find_sdk_and_model(48_000).map(|(root, _, _)| root)
    }

    pub fn nvidia_afx_available() -> bool {
        nvidia_afx_sdk_path().is_some()
    }

    unsafe fn load_sym<T>(module: HMODULE, name: &'static [u8]) -> Result<T, String> {
        let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }.ok_or_else(|| {
            format!(
                "missing export {} in NVAudioEffects.dll",
                String::from_utf8_lossy(&name[..name.len().saturating_sub(1)])
            )
        })?;
        Ok(unsafe { std::mem::transmute_copy(&proc) })
    }

    unsafe fn load_sym_opt<T>(module: HMODULE, name: &'static [u8]) -> Option<T> {
        unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }
            .map(|proc| unsafe { std::mem::transmute_copy(&proc) })
    }

    fn load_api(dll_path: &Path) -> Result<Api, String> {
        let wide: Vec<u16> = dll_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(|error| format!("failed to load {}: {error}", dll_path.display()))?;
        let load = || unsafe {
            Ok(Api {
                _module: module,
                create_effect: load_sym(module, b"NvAFX_CreateEffect\0")?,
                destroy_effect: load_sym(module, b"NvAFX_DestroyEffect\0")?,
                set_string: load_sym(module, b"NvAFX_SetString\0")?,
                set_u32: load_sym_opt(module, b"NvAFX_SetU32\0"),
                set_float: load_sym_opt(module, b"NvAFX_SetFloat\0"),
                get_u32: load_sym_opt(module, b"NvAFX_GetU32\0"),
                load: load_sym(module, b"NvAFX_Load\0")?,
                run: load_sym(module, b"NvAFX_Run\0")?,
            })
        };
        match load() {
            Ok(api) => Ok(api),
            Err(error) => {
                unsafe {
                    let _ = FreeLibrary(module);
                }
                Err(error)
            }
        }
    }

    impl NvidiaDenoiser {
        pub fn new(sample_rate: u32, intensity: f32) -> Result<Self, String> {
            let (_root, dll_path, model_path) = find_sdk_and_model(sample_rate).ok_or_else(|| {
                "NVIDIA Audio Effects SDK (NVAudioEffects.dll + denoiser_48k.trtpkg) not found"
                    .to_owned()
            })?;
            let api = load_api(&dll_path)?;
            let mut handle: NvAfxHandle = std::ptr::null_mut();
            let status =
                unsafe { (api.create_effect)(NVAFX_EFFECT_DENOISER.as_ptr().cast(), &mut handle) };
            if status != NVAFX_STATUS_SUCCESS || handle.is_null() {
                return Err(format!("NvAFX_CreateEffect(denoiser) failed: {status}"));
            }
            let model_c = CString::new(model_path.to_string_lossy().as_bytes())
                .map_err(|_| "invalid model path containing NUL byte".to_owned())?;
            let set_model = unsafe {
                (api.set_string)(
                    handle,
                    NVAFX_PARAM_MODEL_PATH.as_ptr().cast(),
                    model_c.as_ptr(),
                )
            };
            if set_model != NVAFX_STATUS_SUCCESS {
                unsafe {
                    let _ = (api.destroy_effect)(handle);
                }
                return Err(format!("NvAFX_SetString(model_path) failed: {set_model}"));
            }
            if let Some(set_u32) = api.set_u32 {
                // Older redistributables infer sample rate from the .trtpkg model name; ignore unsupported status.
                let _ = unsafe {
                    set_u32(
                        handle,
                        NVAFX_PARAM_INPUT_SAMPLE_RATE.as_ptr().cast(),
                        sample_rate,
                    )
                };
                let _ = unsafe {
                    set_u32(
                        handle,
                        NVAFX_PARAM_OUTPUT_SAMPLE_RATE.as_ptr().cast(),
                        sample_rate,
                    )
                };
            }
            if let Some(set_float) = api.set_float {
                let _ = unsafe {
                    set_float(
                        handle,
                        NVAFX_PARAM_INTENSITY_RATIO.as_ptr().cast(),
                        intensity.clamp(0.0, 1.0),
                    )
                };
            }
            let loaded = unsafe { (api.load)(handle) };
            if loaded != NVAFX_STATUS_SUCCESS {
                unsafe {
                    let _ = (api.destroy_effect)(handle);
                }
                return Err(format!("NvAFX_Load failed: {loaded}"));
            }
            let mut frame_size = 480u32;
            if let Some(get_u32) = api.get_u32 {
                let status = unsafe {
                    get_u32(
                        handle,
                        NVAFX_PARAM_NUM_SAMPLES_PER_FRAME.as_ptr().cast(),
                        &mut frame_size,
                    )
                };
                if status != NVAFX_STATUS_SUCCESS || frame_size == 0 || frame_size > 16_384 {
                    frame_size = 480;
                }
            }
            let frame_size = frame_size as usize;
            Ok(Self {
                handle,
                api,
                frame_size,
                in_fifo: VecDeque::with_capacity(frame_size * 2),
                out_fifo: VecDeque::with_capacity(frame_size * 2),
                scratch_in: vec![0.0; frame_size],
                scratch_out: vec![0.0; frame_size],
            })
        }

        pub fn frame_size(&self) -> usize {
            self.frame_size
        }

        pub fn set_intensity(&mut self, intensity: f32) -> Result<(), String> {
            let Some(set_float) = self.api.set_float else {
                return Err("NvAFX_SetFloat unavailable".to_owned());
            };
            let status = unsafe {
                set_float(
                    self.handle,
                    NVAFX_PARAM_INTENSITY_RATIO.as_ptr().cast(),
                    intensity.clamp(0.0, 1.0),
                )
            };
            if status == NVAFX_STATUS_SUCCESS {
                Ok(())
            } else {
                Err(format!("NvAFX_SetFloat(intensity_ratio) failed: {status}"))
            }
        }

        pub fn reset(&mut self) {
            self.in_fifo.clear();
            self.out_fifo.clear();
        }

        /// Processes `samples` in place, adapting cleanly to the SDK's required frame size.
        pub fn process_frame(&mut self, samples: &mut [f32]) -> Result<(), String> {
            if samples.len() == self.frame_size && self.in_fifo.is_empty() && self.out_fifo.is_empty()
            {
                let in_ptr = samples.as_ptr();
                let out_ptr = self.scratch_out.as_mut_ptr();
                let status = unsafe {
                    (self.api.run)(
                        self.handle,
                        &in_ptr,
                        &out_ptr,
                        self.frame_size as u32,
                        1,
                    )
                };
                if status != NVAFX_STATUS_SUCCESS {
                    return Err(format!("NvAFX_Run failed: {status}"));
                }
                samples.copy_from_slice(&self.scratch_out);
                return Ok(());
            }
            self.in_fifo.extend(samples.iter().copied());
            while self.in_fifo.len() >= self.frame_size {
                for dst in &mut self.scratch_in {
                    *dst = self.in_fifo.pop_front().unwrap_or(0.0);
                }
                let in_ptr = self.scratch_in.as_ptr();
                let out_ptr = self.scratch_out.as_mut_ptr();
                let status = unsafe {
                    (self.api.run)(
                        self.handle,
                        &in_ptr,
                        &out_ptr,
                        self.frame_size as u32,
                        1,
                    )
                };
                if status != NVAFX_STATUS_SUCCESS {
                    return Err(format!("NvAFX_Run failed: {status}"));
                }
                self.out_fifo.extend(self.scratch_out.iter().copied());
            }
            for dst in samples.iter_mut() {
                *dst = self.out_fifo.pop_front().unwrap_or(0.0);
            }
            Ok(())
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    pub struct NvidiaDenoiser;

    impl NvidiaDenoiser {
        pub fn new(_sample_rate: u32, _intensity: f32) -> Result<Self, String> {
            Err("NVIDIA Audio Effects SDK requires Windows".to_owned())
        }
        pub fn frame_size(&self) -> usize {
            480
        }
        pub fn set_intensity(&mut self, _intensity: f32) -> Result<(), String> {
            Err("NVIDIA Audio Effects SDK requires Windows".to_owned())
        }
        pub fn reset(&mut self) {}
        pub fn process_frame(&mut self, _samples: &mut [f32]) -> Result<(), String> {
            Err("NVIDIA Audio Effects SDK requires Windows".to_owned())
        }
    }

    pub fn nvidia_afx_sdk_path() -> Option<PathBuf> {
        None
    }

    pub fn nvidia_afx_available() -> bool {
        false
    }
}

pub use imp::{NvidiaDenoiser, nvidia_afx_available, nvidia_afx_sdk_path};

#[allow(dead_code)]
fn _assert_paths_compiled(_: &Path, _: &PathBuf) {}
