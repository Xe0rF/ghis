//! Claude Code hook and settings integration.

use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use thiserror::Error;

use super::{AgentError, AgentKind, ContextProvider, launcher_spec, resolved_context};
use crate::process::CommandSpec;

pub const SETTINGS_MARKER: &str = "ghis-agent-context-v2";
/// Every marker ghis has ever written.  An exact match on the current marker
/// would make a future bump orphan hooks installed by an older build, and
/// `setup` would append a second copy instead of replacing it.  The marker
/// only records ownership, so matching the family is enough.
const SETTINGS_MARKER_FAMILY: &str = "ghis-agent-context-v";
pub const MAX_HOOK_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_ADDITIONAL_CONTEXT_BYTES: usize = 64 * 1024;
pub const HOOK_CACHE_FILENAME: &str = "claude-context.json";
pub const HOOK_CACHE_INVALID: &str = "claude-context.invalid";
const MAX_CACHED_SESSIONS: usize = 256;
const HOOK_EVENTS: [&str; 3] = ["SessionStart", "UserPromptSubmit", "SubagentStart"];

#[derive(Debug, Error)]
pub enum ClaudeError {
    #[error("Claude hook input exceeds {limit} bytes")]
    InputTooLarge { limit: usize },
    #[error("rendered Claude context exceeds {limit} bytes")]
    ContextTooLarge { limit: usize },
    #[error("invalid Claude hook input: {0}")]
    InvalidInput(#[from] serde_json::Error),
    #[error("Claude settings root must be a JSON object")]
    InvalidSettings,
    #[error("could not access `{path}`: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Agent(#[from] AgentError),
}

#[derive(Deserialize)]
pub struct HookInput {
    hook_event_name: Option<String>,
    session_id: Option<String>,
    agent_id: Option<String>,
    pub cwd: Option<PathBuf>,
    // Remaining fields, including prompt, are intentionally ignored and never
    // copied into output or diagnostics.
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookOutput {
    #[serde(rename = "hookSpecificOutput")]
    pub hook_specific_output: HookSpecificOutput,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookSpecificOutput {
    #[serde(rename = "hookEventName")]
    pub hook_event_name: String,
    #[serde(rename = "additionalContext")]
    pub additional_context: String,
}

/// Handle one hook invocation without ever returning or logging the prompt.
pub fn handle_hook<P: ContextProvider, R: Read>(
    provider: &P,
    input: R,
) -> Result<HookOutput, ClaudeError> {
    read_hook_input(input)?.render(provider)
}

pub fn read_hook_input(mut input: impl Read) -> Result<HookInput, ClaudeError> {
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take((MAX_HOOK_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|source| ClaudeError::Io {
            path: PathBuf::from("<stdin>"),
            source,
        })?;
    if bytes.len() > MAX_HOOK_INPUT_BYTES {
        return Err(ClaudeError::InputTooLarge {
            limit: MAX_HOOK_INPUT_BYTES,
        });
    }
    Ok(serde_json::from_slice(&bytes)?)
}

impl HookInput {
    fn render(&self, provider: &impl ContextProvider) -> Result<HookOutput, ClaudeError> {
        let context = resolved_context(provider, AgentKind::Claude)?;
        if context.len() > MAX_ADDITIONAL_CONTEXT_BYTES {
            return Err(ClaudeError::ContextTooLarge {
                limit: MAX_ADDITIONAL_CONTEXT_BYTES,
            });
        }
        Ok(HookOutput {
            hook_specific_output: HookSpecificOutput {
                hook_event_name: self
                    .hook_event_name
                    .clone()
                    .unwrap_or_else(|| "SessionStart".into()),
                additional_context: context,
            },
        })
    }

    pub fn run(
        &self,
        provider: &impl ContextProvider,
        cache_dir: &Path,
        writer: impl Write,
    ) -> Result<(), ClaudeError> {
        let output = self.render(provider)?;
        let event = output.hook_specific_output.hook_event_name.as_str();
        // 子 Agent 的上下文独立，即使共用 session_id 也不能覆盖主会话的记录。
        let Some(session) = self
            .session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        else {
            return write_hook_output(&output, writer);
        };
        if self.agent_id.is_some() || !matches!(event, "SessionStart" | "UserPromptSubmit") {
            return write_hook_output(&output, writer);
        }
        let Ok(mut cache) = HookCache::open(cache_dir) else {
            // 未持锁时不能覆盖其他进程的更新，但本次发送后旧摘要也不再可靠。
            let _ = fs::File::create_new(cache_dir.join(HOOK_CACHE_INVALID));
            return write_hook_output(&output, writer);
        };
        let key = format!("{:x}", Sha256::digest(session));
        let context = &output.hook_specific_output.additional_context;
        let digest = format!("{:x}", Sha256::digest(context));
        let unchanged = cache
            .entries
            .iter()
            .any(|(id, value)| id == &key && value == &digest);
        // 恢复或压缩后即使会话 ID 未变，模型也需要重新获得身份。
        if unchanged && event == "UserPromptSubmit" {
            return Ok(());
        }
        write_hook_output(&output, writer)?;
        if !unchanged && cache.remember(key, digest).is_err() {
            let _ = fs::File::create_new(cache_dir.join(HOOK_CACHE_INVALID));
        }
        Ok(())
    }
}

struct HookCache {
    _lock: fs::File,
    path: PathBuf,
    entries: Vec<(String, String)>,
}

impl HookCache {
    fn open(directory: &Path) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        let path = directory.join(HOOK_CACHE_FILENAME);
        // 在独立文件上加锁，原子替换缓存时锁仍有效。
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("json.lock"))?;
        lock.try_lock()?;
        let invalid = directory.join(HOOK_CACHE_INVALID);
        if invalid.try_exists()? {
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
            fs::remove_file(invalid)?;
        }
        let entries = match fs::File::open(&path) {
            Ok(file) => {
                serde_json::from_reader(BufReader::new(file.take(64 * 1024))).unwrap_or_default()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            _lock: lock,
            path,
            entries,
        })
    }

    fn remember(&mut self, key: String, digest: String) -> io::Result<()> {
        self.entries.retain(|(id, _)| id != &key);
        self.entries.insert(0, (key, digest));
        self.entries.truncate(MAX_CACHED_SESSIONS);
        crate::platform::atomic_write(&self.path, &serde_json::to_vec(&self.entries)?)
    }
}

pub fn write_hook_output(output: &HookOutput, mut writer: impl Write) -> Result<(), ClaudeError> {
    serde_json::to_writer(&mut writer, output)?;
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|source| ClaudeError::Io {
            path: PathBuf::from("<stdout>"),
            source,
        })
}

/// Hook command installed in Claude settings.
pub fn hook_command(ghis: &Path, config: Option<&Path>) -> String {
    let mut parts = vec![shell_word(ghis.as_os_str())];
    if let Some(config) = config {
        parts.push("--config".into());
        parts.push(shell_word(config.as_os_str()));
    }
    parts.extend(["agent".into(), "hook".into(), "claude".into()]);
    parts.join(" ")
}

/// Merge ghis hooks while preserving unknown settings and unrelated hooks.
pub fn setup_settings(
    path: &Path,
    ghis: &Path,
    config: Option<&Path>,
) -> Result<bool, ClaudeError> {
    let mut root = read_settings(path)?;
    let object = root.as_object_mut().ok_or(ClaudeError::InvalidSettings)?;
    let hooks = object.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().ok_or(ClaudeError::InvalidSettings)?;
    let command = hook_command(ghis, config);
    let entry = managed_hook_entry(&command);
    let mut changed = false;

    for event in HOOK_EVENTS {
        let array = hooks.entry(event).or_insert_with(|| json!([]));
        let array = array.as_array_mut().ok_or(ClaudeError::InvalidSettings)?;
        let matches = array
            .iter()
            .enumerate()
            .filter_map(|(index, value)| is_managed_entry(value).then_some(index))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => {
                array.push(entry.clone());
                changed = true;
            }
            [index] if array[*index] == entry => {}
            [first, rest @ ..] => {
                array[*first] = entry.clone();
                for index in rest.iter().rev() {
                    array.remove(*index);
                }
                changed = true;
            }
        }
    }
    if changed {
        atomic_write_json(path, &root)?;
    }
    Ok(changed)
}

/// Remove only entries marked as ghis-owned. Repeated uninstall is a no-op.
pub fn uninstall_settings(path: &Path) -> Result<bool, ClaudeError> {
    if !path.exists() {
        return Ok(false);
    }
    let mut root = read_settings(path)?;
    let object = root.as_object_mut().ok_or(ClaudeError::InvalidSettings)?;
    let Some(hooks) = object.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let mut changed = false;
    for event in HOOK_EVENTS {
        if let Some(array) = hooks.get_mut(event).and_then(Value::as_array_mut) {
            let before = array.len();
            array.retain(|value| !is_managed_entry(value));
            changed |= before != array.len();
        }
    }
    if changed {
        atomic_write_json(path, &root)?;
    }
    Ok(changed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsStatus {
    pub session_start: bool,
    pub user_prompt_submit: bool,
    pub subagent_start: bool,
}

impl SettingsStatus {
    pub fn installed(self) -> bool {
        self.session_start && self.user_prompt_submit && self.subagent_start
    }
}

pub fn settings_status(path: &Path) -> Result<SettingsStatus, ClaudeError> {
    if !path.exists() {
        return Ok(SettingsStatus {
            session_start: false,
            user_prompt_submit: false,
            subagent_start: false,
        });
    }
    let root = read_settings(path)?;
    let present = |event: &str| {
        root.get("hooks")
            .and_then(|value| value.get(event))
            .and_then(Value::as_array)
            .is_some_and(|entries| entries.iter().any(is_managed_entry))
    };
    Ok(SettingsStatus {
        session_start: present("SessionStart"),
        user_prompt_submit: present("UserPromptSubmit"),
        subagent_start: present("SubagentStart"),
    })
}

pub fn run_spec<P: ContextProvider>(
    provider: &P,
    program: impl Into<std::ffi::OsString>,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
    cwd: &Path,
) -> Result<CommandSpec, AgentError> {
    let context = resolved_context(provider, AgentKind::Claude)?;
    if context.len() > MAX_ADDITIONAL_CONTEXT_BYTES {
        return Err(AgentError::Context(Box::new(
            ClaudeError::ContextTooLarge {
                limit: MAX_ADDITIONAL_CONTEXT_BYTES,
            },
        )));
    }
    let mut argv = vec!["--append-system-prompt".into(), context.into()];
    // Keep any user-provided --append-system-prompt entries intact and add our
    // context as another occurrence. Claude Code stacks repeated options,
    // while argv preservation means existing --model/-C/subcommands retain
    // their normal parsing semantics.
    argv.extend(args.into_iter().map(Into::into));
    Ok(launcher_spec(program, argv, cwd))
}

fn managed_hook_entry(command: &str) -> Value {
    json!({
        "matcher": "",
        "hooks": [{
            "type": "command",
            "command": command,
            "statusMessage": SETTINGS_MARKER
        }]
    })
}

fn is_managed_entry(value: &Value) -> bool {
    value
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook.get("statusMessage")
                    .and_then(Value::as_str)
                    .is_some_and(|marker| marker.starts_with(SETTINGS_MARKER_FAMILY))
            })
        })
}

fn read_settings(path: &Path) -> Result<Value, ClaudeError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(ClaudeError::InvalidInput),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(source) => Err(ClaudeError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<(), ClaudeError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ClaudeError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|source| ClaudeError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    serde_json::to_writer_pretty(temp.as_file_mut(), value)?;
    temp.as_file_mut()
        .write_all(b"\n")
        .map_err(|source| ClaudeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    temp.as_file_mut()
        .sync_all()
        .map_err(|source| ClaudeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    temp.persist(path).map_err(|error| ClaudeError::Io {
        path: path.to_path_buf(),
        source: error.error,
    })?;
    Ok(())
}

fn shell_word(value: &std::ffi::OsStr) -> String {
    let value = value.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\\''"))
}
