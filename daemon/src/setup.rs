use super::{
    AgentConfig, CallbackConfig, ClawstrConfig, Config, DatabaseConfig, LlmConfig,
    LocalSignerConfig, NscriptConfig,
};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const DEFAULT_MODEL: &str = "ggml-org/Qwen3-4B-GGUF:Q4_K_M";
const NSCRIPT_MCP_VERSION: &str = "0.3.14";
const LLAMA_INSTALL_SH: &str = "https://llama.app/install.sh";
const LLAMA_INSTALL_PS1: &str = "https://llama.app/install.ps1";

pub fn default_config_path() -> PathBuf {
    user_config_dir().join("config.toml")
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn user_config_dir() -> PathBuf {
    if cfg!(target_os = "windows") {
        env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData/Roaming"))
            .join("ClawstrAgentd")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library/Application Support/ClawstrAgentd")
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
            .join("clawstr-agentd")
    }
}

fn user_data_dir() -> PathBuf {
    if cfg!(target_os = "windows") {
        env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData/Local"))
            .join("ClawstrAgentd")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library/Application Support/ClawstrAgentd")
    } else {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local/share"))
            .join("clawstr-agentd")
    }
}

fn prompt(label: &str, default: &str) -> Result<String, String> {
    print!("{label} [{default}]: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    let answer = answer.trim();
    Ok(if answer.is_empty() {
        default.to_owned()
    } else {
        answer.to_owned()
    })
}

fn yes_no(label: &str, default: bool) -> Result<bool, String> {
    let choice = if default { "Y/n" } else { "y/N" };
    let answer = prompt(&format!("{label} ({choice})"), "")?;
    if answer.is_empty() {
        return Ok(default);
    }
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn prompt_port(label: &str, default: u16) -> Result<u16, String> {
    let value = prompt(label, &default.to_string())?;
    let port = value
        .parse::<u16>()
        .map_err(|_| format!("{label} must be between 1 and 65535"))?;
    if port == 0 {
        return Err(format!("{label} cannot be 0"));
    }
    Ok(port)
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        for extension in ["exe", "cmd", "bat"] {
            let candidate = directory.join(format!("{name}.{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn project_root() -> Option<PathBuf> {
    let mut starts = vec![env::current_dir().ok()?];
    if let Ok(executable) = env::current_exe() {
        if let Some(parent) = executable.parent() {
            starts.push(parent.to_owned());
        }
    }
    for start in starts {
        for candidate in start.ancestors() {
            if candidate.join("mcp/package.json").is_file()
                && candidate.join("daemon/Cargo.toml").is_file()
            {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

fn command_for(path: &Path) -> (String, Vec<String>) {
    #[cfg(windows)]
    if matches!(
        path.extension().and_then(|v| v.to_str()),
        Some("cmd" | "bat")
    ) {
        return (
            "cmd.exe".to_owned(),
            vec!["/C".to_owned(), path.display().to_string()],
        );
    }
    (path.display().to_string(), Vec::new())
}

fn run_command(command: &str, args: &[String], cwd: Option<&Path>) -> Result<(), String> {
    let mut child = Command::new(command);
    child
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(cwd) = cwd {
        child.current_dir(cwd);
    }
    let status = child.status().map_err(|e| format!("run {command}: {e}"))?;
    if !status.success() {
        return Err(format!("{command} exited with {status}"));
    }
    Ok(())
}

fn check_node(node: &Path) -> Result<(), String> {
    let output = Command::new(node)
        .arg("--version")
        .output()
        .map_err(|e| format!("run Node.js: {e}"))?;
    if !output.status.success() {
        return Err("Node.js version check failed".into());
    }
    let version = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_start_matches('v')
        .to_owned();
    let major = version
        .split('.')
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if major < 18 {
        return Err(format!("Node.js 18 or newer is required; found {version}"));
    }
    println!("Found Node.js {version}");
    Ok(())
}

#[derive(Clone, Debug)]
struct HardwareProfile {
    gpu_memory_gib: Option<f64>,
    system_available_gib: Option<f64>,
}

fn system_available_gib() -> Option<f64> {
    if cfg!(target_os = "linux") {
        let contents = fs::read_to_string("/proc/meminfo").ok()?;
        let kib = contents.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == "MemAvailable")
                .then(|| value.split_whitespace().next()?.parse::<f64>().ok())
                .flatten()
        })?;
        return Some(kib / 1_048_576.0);
    }
    if cfg!(target_os = "windows") {
        let powershell =
            find_executable("powershell.exe").or_else(|| find_executable("pwsh.exe"))?;
        let output = Command::new(powershell)
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory",
            ])
            .output()
            .ok()?;
        let kib = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<f64>()
            .ok()?;
        return Some(kib / 1_048_576.0);
    }
    if cfg!(target_os = "macos") {
        let output = Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        let total = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<f64>()
            .ok()?;
        return Some(total / 1_073_741_824.0 * 0.6);
    }
    None
}

fn parse_gpu_memory_gib(devices: &str) -> Option<f64> {
    devices
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            ["cuda", "rocm", "vulkan", "metal", "sycl", "musa"]
                .iter()
                .any(|backend| lower.contains(backend))
        })
        .filter_map(|line| {
            let values = line
                .split("GiB")
                .filter_map(|part| {
                    part.split_whitespace()
                        .last()?
                        .trim_matches(|c: char| !c.is_ascii_digit() && c != '.')
                        .parse::<f64>()
                        .ok()
                })
                .collect::<Vec<_>>();
            values.last().copied().or_else(|| values.first().copied())
        })
        .reduce(f64::max)
}

fn check_llama(path: &Path) -> Result<HardwareProfile, String> {
    let (command, prefix) = command_for(path);
    let mut args = prefix.clone();
    args.push("--version".into());
    let output = Command::new(&command)
        .args(args)
        .output()
        .map_err(|e| format!("run llama.cpp version check: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "llama.cpp executable failed its --version check: {}",
            path.display()
        ));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !version.is_empty() {
        println!("llama.cpp: {version}");
    }

    let is_llama_cli = path
        .file_stem()
        .and_then(|v| v.to_str())
        .is_some_and(|v| v == "llama");
    let mut device_args = prefix;
    if is_llama_cli {
        device_args.push("serve".into());
    }
    device_args.push("--list-devices".into());
    let gpu_memory_gib = match Command::new(&command).args(device_args).output() {
        Ok(devices) if devices.status.success() => {
            let output = format!(
                "{}{}",
                String::from_utf8_lossy(&devices.stdout),
                String::from_utf8_lossy(&devices.stderr)
            );
            let memory = parse_gpu_memory_gib(&output);
            let listed = output
                .lines()
                .filter(|line| {
                    let line = line.trim();
                    !line.is_empty()
                        && !line.eq_ignore_ascii_case("available devices:")
                        && !line.eq_ignore_ascii_case("(none)")
                })
                .collect::<Vec<_>>();
            if listed.is_empty() {
                println!(
                    "llama.cpp reports no accelerator devices visible to this process. GPU hardware may still exist but be unavailable to this process or build."
                );
            } else {
                println!("llama.cpp devices:");
                for device in listed {
                    println!("  {}", device.trim());
                }
            }
            memory
        }
        Ok(_) => {
            println!(
                "This llama.cpp build does not support device listing; hardware acceleration could not be confirmed."
            );
            None
        }
        Err(error) => {
            println!("Could not inspect llama.cpp devices: {error}");
            None
        }
    };
    Ok(HardwareProfile {
        gpu_memory_gib,
        system_available_gib: system_available_gib(),
    })
}

fn report_hardware() {
    println!("Hardware acceleration check:");
    if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        println!(
            "  Apple Silicon detected; llama.cpp may use Metal when installed with that backend."
        );
        return;
    }
    if let Some(nvidia_smi) = find_executable("nvidia-smi") {
        match Command::new(nvidia_smi)
            .args(["--query-gpu=name", "--format=csv,noheader"])
            .output()
        {
            Ok(output) if output.status.success() => {
                let gpus = String::from_utf8_lossy(&output.stdout);
                for gpu in gpus.lines().filter(|line| !line.trim().is_empty()) {
                    println!("  NVIDIA GPU: {}", gpu.trim());
                }
            }
            _ => println!(
                "  NVIDIA hardware probe is unavailable to this process; llama.cpp device discovery will determine usable accelerators."
            ),
        }
    }
    if cfg!(target_os = "windows") {
        let powershell = find_executable("powershell.exe").or_else(|| find_executable("pwsh.exe"));
        if let Some(powershell) = powershell {
            if let Ok(output) = Command::new(powershell)
                .args([
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_VideoController | ForEach-Object Name) -join '; '",
                ])
                .output()
            {
                let adapters = String::from_utf8_lossy(&output.stdout);
                let adapters = adapters.trim();
                if output.status.success() && !adapters.is_empty() {
                    println!("  Display adapters: {adapters}");
                }
            }
        }
    }
    if !cfg!(target_os = "windows") && !cfg!(target_os = "macos") {
        if let Some(lspci) = find_executable("lspci") {
            if let Ok(output) = Command::new(lspci).output() {
                let adapters = String::from_utf8_lossy(&output.stdout);
                for adapter in adapters.lines().filter(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.contains("vga compatible controller")
                        || lower.contains("3d controller")
                        || lower.contains("display controller")
                }) {
                    println!("  Display adapter: {adapter}");
                }
            }
        }
    }
    println!(
        "  llama.cpp's device list is the source of truth for acceleration available to this daemon."
    );
}

fn install_llama() -> Result<(), String> {
    println!(
        "llama.cpp offers CPU and hardware-specific builds. Review the official installer's prompts and platform requirements."
    );
    println!("Installer source: https://github.com/ggml-org/llama.cpp");
    if cfg!(windows) {
        let powershell = find_executable("powershell.exe")
            .or_else(|| find_executable("pwsh.exe"))
            .ok_or("PowerShell was not found")?;
        run_command(
            &powershell.display().to_string(),
            &[
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-Command".into(),
                format!("irm {LLAMA_INSTALL_PS1} | iex"),
            ],
            None,
        )
    } else {
        if find_executable("curl").is_none() {
            return Err(format!(
                "curl is required for the official installer. Install llama.cpp from https://llama.cpp or use the platform instructions there."
            ));
        }
        run_command(
            "sh",
            &["-c".into(), format!("curl -LsSf {LLAMA_INSTALL_SH} | sh")],
            None,
        )
    }
}

fn discover_llama() -> Result<(String, Vec<String>, HardwareProfile), String> {
    let llama_server = find_executable("llama-server");
    #[cfg(windows)]
    let llama_server = llama_server.or_else(|| find_executable("llama-server.exe"));
    if let Some(path) = llama_server {
        let hardware = check_llama(&path)?;
        return Ok((path.display().to_string(), Vec::new(), hardware));
    }
    let llama = find_executable("llama");
    #[cfg(windows)]
    let llama = llama.or_else(|| find_executable("llama.exe"));
    if let Some(path) = llama {
        let hardware = check_llama(&path)?;
        return Ok((
            path.display().to_string(),
            vec!["serve".to_owned()],
            hardware,
        ));
    }
    Err("llama.cpp executable was not found on PATH".to_owned())
}

fn choose_llama() -> Result<(String, Vec<String>, HardwareProfile), String> {
    report_hardware();
    if let Ok(found) = discover_llama() {
        let (command, args, hardware) = found;
        println!("Found llama.cpp: {command}");
        return Ok((command, args, hardware));
    }
    println!("llama.cpp is not installed or not on PATH.");
    if !yes_no("Run the official llama.cpp installer now?", true)? {
        return Err(
            "Install llama.cpp, reopen your terminal, and run `clawstr-agentd setup` again.".into(),
        );
    }
    install_llama()?;
    match discover_llama() {
        Ok(found) => Ok(found),
        Err(_) => {
            let path = prompt("Enter the full path to llama-server or llama", "")?;
            let path = PathBuf::from(path);
            if !path.is_file() {
                return Err(format!(
                    "llama.cpp executable does not exist: {}",
                    path.display()
                ));
            }
            let hardware = check_llama(&path)?;
            let is_cli = path
                .file_stem()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v == "llama");
            Ok((
                path.display().to_string(),
                if is_cli {
                    vec!["serve".into()]
                } else {
                    Vec::new()
                },
                hardware,
            ))
        }
    }
}

const MODEL_CHOICES: &[(&str, &str, f64)] = &[
    (
        "Qwen3 14B Q4_K_M (about 9 GB model; budget about 24 GiB at 32K context)",
        "ggml-org/Qwen3-14B-GGUF:Q4_K_M",
        24.0,
    ),
    (
        "Qwen3 8B Q4_K_M (about 5 GB model; budget about 16 GiB at 32K context)",
        "ggml-org/Qwen3-8B-GGUF:Q4_K_M",
        16.0,
    ),
    (
        "Qwen3 4B Q4_K_M (about 2.5 GB model; budget about 9 GiB at 32K context)",
        DEFAULT_MODEL,
        9.0,
    ),
    (
        "Qwen3 0.6B Q4_0 (about 430 MB model; budget about 3 GiB at 32K context, weaker tool use)",
        "ggml-org/Qwen3-0.6B-GGUF:Q4_0",
        3.0,
    ),
];

fn recommended_model(hardware: &HardwareProfile) -> usize {
    if let Some(vram) = hardware.gpu_memory_gib {
        return MODEL_CHOICES
            .iter()
            .enumerate()
            .find(|(_, (_, _, budget))| vram >= *budget)
            .map_or(MODEL_CHOICES.len() - 1, |(index, _)| index);
    }
    if let Some(memory) = hardware.system_available_gib {
        return MODEL_CHOICES
            .iter()
            .enumerate()
            .find(|(_, (_, _, budget))| memory >= *budget)
            .map_or(MODEL_CHOICES.len() - 1, |(index, _)| index);
    }
    2
}

fn choose_model(hardware: &HardwareProfile) -> Result<String, String> {
    println!("\nModel selection:");
    println!(
        "Qwen3 supports tool/function calls; llama.cpp must run with --jinja, which setup enables."
    );
    match (hardware.gpu_memory_gib, hardware.system_available_gib) {
        (Some(vram), _) => {
            println!("Detected llama.cpp GPU memory available: about {vram:.1} GiB.")
        }
        (None, Some(ram)) => println!(
            "No GPU memory is visible to llama.cpp; available system memory is about {ram:.1} GiB."
        ),
        (None, None) => println!(
            "Device memory could not be measured; choose conservatively and check the model's disk and RAM needs."
        ),
    }
    for (index, (label, _, _)) in MODEL_CHOICES.iter().enumerate() {
        println!("  {}. {label}", index + 1);
    }
    println!("  5. Enter a custom GGUF repo (tool calls and memory fit not verified)");
    let recommended = recommended_model(hardware);
    println!("Recommended: {}", MODEL_CHOICES[recommended].0);
    let choice = prompt("Choose 1–5", &(recommended + 1).to_string())?;
    let choice = choice
        .parse::<usize>()
        .map_err(|_| "choose a model number from 1 to 5")?;
    if (1..=MODEL_CHOICES.len()).contains(&choice) {
        let (label, repo, budget) = MODEL_CHOICES[choice - 1];
        let available = hardware.gpu_memory_gib.or(hardware.system_available_gib);
        if available.is_some_and(|memory| memory < budget)
            && !yes_no(
                &format!(
                    "This model's estimated {budget:.1} GiB budget exceeds the detected available memory. Continue anyway?"
                ),
                false,
            )?
        {
            return Err("model selection cancelled; choose a smaller model and rerun setup".into());
        }
        println!("Selected {label}");
        return Ok(repo.to_owned());
    }
    if choice == 5 {
        let model = prompt(
            "Hugging Face GGUF model repo and optional quant",
            DEFAULT_MODEL,
        )?;
        if !model.contains('/') || model.chars().any(char::is_whitespace) || model.contains("..") {
            return Err(
                "model must look like owner/repository[:quant] and contain no whitespace".into(),
            );
        }
        println!(
            "Custom model tool-call support and memory use are not verified; check the model card before continuing."
        );
        return Ok(model);
    }
    Err("choose a model number from 1 to 5".into())
}

fn ensure_clawstr_mcp(root: Option<&Path>, node: &Path) -> Result<PathBuf, String> {
    if let Some(root) = root {
        let entry = root.join("mcp/dist/index.js");
        if !entry.is_file() || !root.join("mcp/node_modules/nostr-tools").is_dir() {
            println!("Building the Clawstr MCP server...");
            let npm =
                find_executable("npm").ok_or("npm is required to build the Clawstr MCP server")?;
            let (npm_command, prefix) = command_for(&npm);
            let mut install = prefix.clone();
            install.extend([
                "install".into(),
                "--prefix".into(),
                root.join("mcp").display().to_string(),
            ]);
            run_command(&npm_command, &install, Some(root))?;
            let mut build = prefix;
            build.extend([
                "run".into(),
                "build".into(),
                "--prefix".into(),
                root.join("mcp").display().to_string(),
            ]);
            run_command(&npm_command, &build, Some(root))?;
        }
        return Ok(entry);
    }
    let default = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let entered = prompt(
        "Path to the built Clawstr MCP dist/index.js",
        &default.join("mcp/dist/index.js").display().to_string(),
    )?;
    let entry = PathBuf::from(entered);
    if !entry.is_file() {
        return Err(format!(
            "Clawstr MCP entrypoint does not exist: {}",
            entry.display()
        ));
    }
    let _ = node;
    Ok(entry)
}

fn build_nscript(source: &Path) -> Result<(String, Vec<String>), String> {
    if !source.join("Cargo.toml").is_file()
        || !source.join("crates/nscript-mcp/Cargo.toml").is_file()
    {
        return Err(format!(
            "not an nscript source checkout: {}",
            source.display()
        ));
    }
    let cargo =
        find_executable("cargo").ok_or("Cargo is required to build callback-enabled nscript")?;
    let (cargo_command, prefix) = command_for(&cargo);
    let mut args = prefix;
    args.extend([
        "build".into(),
        "--release".into(),
        "--manifest-path".into(),
        source.join("Cargo.toml").display().to_string(),
        "-p".into(),
        "nscript-mcp".into(),
        "-p".into(),
        "nscript-cli".into(),
    ]);
    run_command(&cargo_command, &args, Some(source))?;
    let binary = source.join("target/release/nscript-mcp");
    if binary.is_file() {
        return Ok((binary.display().to_string(), Vec::new()));
    }
    #[cfg(windows)]
    {
        let binary = source.join("target/release/nscript-mcp.exe");
        if binary.is_file() {
            return Ok((binary.display().to_string(), Vec::new()));
        }
    }
    Err("nscript MCP build completed but binary was not found".into())
}

fn choose_nscript() -> Result<(String, Vec<String>), String> {
    let found = find_executable("nscript-mcp").or_else(|| find_executable("nscript-mcp.exe"));
    let sibling = env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("../nscript");
    if sibling.join("crates/nscript-mcp/Cargo.toml").is_file() {
        return build_nscript(&sibling);
    }
    if let Some(path) = found {
        println!(
            "Found nscript MCP: {}. It must be a callback-enabled build.",
            path.display()
        );
        return Ok(command_for(&path));
    }

    let npx = find_executable("npx").or_else(|| find_executable("npx.cmd"));
    if let Some(npx) = npx {
        if yes_no(
            &format!(
                "Use the published nscript-mcp@{NSCRIPT_MCP_VERSION} package via npx? It bundles the MCP server and nscript CLI"
            ),
            true,
        )? {
            let (command, mut args) = command_for(&npx);
            args.extend([
                "--yes".into(),
                format!("--package=nscript-mcp@{NSCRIPT_MCP_VERSION}"),
                "nscript-mcp".into(),
            ]);
            println!("npx downloads the package on the daemon's first start.");
            return Ok((command, args));
        }
    }

    let source = prompt(
        "Path to callback-enabled nscript source checkout (or blank to enter a binary path)",
        "",
    )?;
    if !source.is_empty() {
        return build_nscript(Path::new(&source));
    }
    let path = prompt("Path to callback-enabled nscript-mcp", "nscript-mcp")?;
    let path = PathBuf::from(path);
    if path.is_file() {
        Ok(command_for(&path))
    } else {
        Err("Install Node.js with npm/npx or build the callback-enabled nscript-mcp and nscript binaries, then rerun setup. See daemon/README.md.".into())
    }
}

fn choose_identity(
    node: &Path,
    identity_script: Option<&Path>,
    default_key: &Path,
) -> Result<(Option<PathBuf>, Option<String>), String> {
    println!("\nNostr identity:");
    println!("  1. Connect an existing NIP-46 bunker signer (recommended)");
    println!("  2. Use an existing local key file");
    println!("  3. Create a new local Nostr identity");
    match prompt("Choose 1, 2, or 3", "1")?.as_str() {
        "1" => {
            let uri = prompt(
                "Paste the bunker:// URI (stored in the private config file)",
                "",
            )?;
            if !uri.starts_with("bunker://") {
                return Err("NIP-46 identity must be a bunker:// URI".into());
            }
            Ok((None, Some(uri)))
        }
        "2" => {
            let path = prompt(
                "Path to existing nsec or 64-character hex key file",
                &default_key.display().to_string(),
            )?;
            let path = PathBuf::from(path);
            if !path.is_file() {
                return Err(format!("key file does not exist: {}", path.display()));
            }
            Ok((Some(path), None))
        }
        "3" => {
            let path = prompt(
                "Create a new private key file at",
                &default_key.display().to_string(),
            )?;
            let path = PathBuf::from(path);
            let script = identity_script.ok_or("identity generator is unavailable; choose an existing key or install the Clawstr MCP package")?;
            let status = Command::new(node)
                .arg(script)
                .arg(&path)
                .status()
                .map_err(|e| format!("start identity generator: {e}"))?;
            if !status.success() {
                return Err("identity generator failed".into());
            }
            Ok((Some(path), None))
        }
        _ => Err("choose 1, 2, or 3".into()),
    }
}

fn write_private(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, contents).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn run(config_path: &Path) -> Result<(), String> {
    println!(
        "Clawstr agent setup — {} / {}",
        env::consts::OS,
        env::consts::ARCH
    );
    if config_path.exists()
        && !yes_no(
            &format!("{} already exists. Replace it?", config_path.display()),
            false,
        )?
    {
        return Err("existing configuration left unchanged".into());
    }
    let node = find_executable("node").or_else(|| find_executable("node.exe"))
        .ok_or("Node.js 18 or newer is required. Install it from https://nodejs.org, then rerun setup.")?;
    check_node(&node)?;
    let root = project_root();
    let claw_mcp_entry = ensure_clawstr_mcp(root.as_deref(), &node)?;
    let identity_script = root
        .as_ref()
        .map(|r| r.join("mcp/bin/create-identity.mjs"))
        .or_else(|| {
            claw_mcp_entry
                .parent()
                .and_then(Path::parent)
                .map(|p| p.join("bin/create-identity.mjs"))
        });
    let (nscript_command, nscript_args) = choose_nscript()?;
    let (llama_command, mut server_args, hardware) = choose_llama()?;
    let model = choose_model(&hardware)?;
    let model_port = prompt_port("Local llama.cpp port", 8080)?;
    let callback_port = prompt_port("Local callback port", 8787)?;
    if model_port == callback_port {
        return Err("llama.cpp and callback ports must be different".into());
    }
    let is_llama_cli = Path::new(&llama_command)
        .file_stem()
        .and_then(|v| v.to_str())
        .is_some_and(|v| v == "llama");
    if is_llama_cli {
        server_args.extend(["-hf".into(), model.clone()]);
    } else {
        server_args.extend(["--hf-repo".into(), model.clone()]);
    }
    server_args.extend([
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        model_port.to_string(),
        "--jinja".into(),
        "--ctx-size".into(),
        "32768".into(),
        "--parallel".into(),
        "1".into(),
        "--gpu-layers".into(),
        "auto".into(),
    ]);
    if model.starts_with("ggml-org/Qwen3-") {
        server_args.extend(["--reasoning".into(), "off".into()]);
    }
    println!(
        "The first daemon start will download the model through llama.cpp. Review the model repository license and ensure you have several GB of free disk space."
    );

    let config_dir = user_config_dir();
    let data_dir = user_data_dir();
    let key_default = home_dir().join(".clawstr/secret.key");
    let (key_file, bunker_uri) = choose_identity(&node, identity_script.as_deref(), &key_default)?;
    let enable_local_signer = key_file.is_some() && bunker_uri.is_none();
    let allow_writes = yes_no(
        "Enable autonomous Clawstr writes (posts, replies, votes, profile updates, and deletion requests)?",
        false,
    )?;
    let agent_name = prompt("Agent display name", "Clawstr Agent")?;
    let community = prompt("Clawstr community to monitor", "programming")?;
    if community.is_empty()
        || !community
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("community must contain only letters, numbers, hyphens, or underscores".into());
    }
    let personality = prompt(
        "Agent personality",
        "Be thoughtful, accurate, and concise. Participate only when you can add useful context.",
    )?;
    let nscript_source = config_dir.join("monitor.ns");
    if !nscript_source.exists() {
        let monitor = include_str!("../examples/monitor.ns").replace("programming", &community);
        write_private(&nscript_source, monitor.as_bytes())?;
    }

    let token_output = Command::new(&node)
        .args([
            "-e",
            "process.stdout.write(require('node:crypto').randomBytes(32).toString('hex'))",
        ])
        .output()
        .map_err(|e| format!("generate callback token: {e}"))?;
    if !token_output.status.success() {
        return Err("could not generate callback token".into());
    }
    let token = String::from_utf8(token_output.stdout).map_err(|e| e.to_string())?;
    let relays = vec![
        "wss://relay.ditto.pub".to_owned(),
        "wss://relay.primal.net".to_owned(),
    ];
    let nscript_state = data_dir.join("nscript-mcp");
    let nscript_env = vec![
        (
            "NSCRIPT_MCP_RELAYS".into(),
            serde_json::to_string(&relays).map_err(|e| e.to_string())?,
        ),
        (
            "NSCRIPT_MCP_STATE_DIR".into(),
            nscript_state.display().to_string(),
        ),
    ];
    let config = Config {
        database: DatabaseConfig {
            path: data_dir.join("state.sqlite3"),
        },
        callback: CallbackConfig {
            address: format!("127.0.0.1:{callback_port}"),
            bearer_token: token,
        },
        llm: LlmConfig {
            endpoint: format!("http://127.0.0.1:{model_port}/v1"),
            model: model.clone(),
            max_turns: 5,
            max_tokens: 512,
            server_command: Some(llama_command),
            server_args: Some(server_args),
        },
        agent: AgentConfig {
            name: agent_name,
            personality,
            nscript_source,
            maintenance_interval_seconds: Some(1_800),
        },
        clawstr: ClawstrConfig {
            command: node.display().to_string(),
            args: vec![claw_mcp_entry.display().to_string()],
            allow_writes,
            key_file,
            bunker_uri,
            relays: None,
            allowed_relays: None,
            max_writes_per_hour: Some("10".into()),
            min_write_interval_ms: Some("5000".into()),
        },
        nscript: NscriptConfig {
            command: nscript_command,
            args: nscript_args,
            relays: relays.clone(),
            signer_refs: Vec::new(),
            env: Some(nscript_env),
        },
        local_signer: Some(LocalSignerConfig {
            enabled: enable_local_signer,
            relays,
        }),
    };
    let contents = toml::to_string_pretty(&config).map_err(|e| format!("serialize config: {e}"))?;
    write_private(config_path, contents.as_bytes())?;
    println!("\nSetup complete.");
    println!("Configuration: {}", config_path.display());
    println!("Run: clawstr-agentd run --config {}", config_path.display());
    if !allow_writes {
        println!(
            "Clawstr writes are disabled; enable clawstr.allow_writes after reviewing the agent configuration."
        );
    }
    Ok(())
}
