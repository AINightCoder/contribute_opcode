use anyhow::Result;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
/// Shared module for detecting Claude Code binary installations
/// Supports NVM installations, aliased paths, and version-based selection
use std::path::PathBuf;
use std::process::Command;
use std::collections::HashMap;
use tauri::Manager;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Create a Command with hidden window on Windows to avoid showing console popups
fn create_hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    
    cmd
}

/// Create a tokio Command with hidden window on Windows to avoid showing console popups
pub fn create_hidden_tokio_command(program: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    
    // Load environment variables from Claude settings.json
    let claude_env_vars = load_claude_env_vars();
    
    // Apply Claude configuration environment variables
    for (key, value) in &claude_env_vars {
        debug!("Setting Claude env var in tokio command: {}={}", key, value);
        cmd.env(key, value);
    }
    
    cmd
}

/// Type of Claude installation
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum InstallationType {
    /// System-installed binary
    System,
    /// Custom path specified by user
    Custom,
}

/// Represents a Claude installation with metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeInstallation {
    /// Full path to the Claude binary
    pub path: String,
    /// Version string if available
    pub version: Option<String>,
    /// Source of discovery (e.g., "nvm", "system", "homebrew", "which")
    pub source: String,
    /// Type of installation
    pub installation_type: InstallationType,
}

/// Main function to find the Claude binary
/// Checks database first for stored path and preference, then prioritizes accordingly
pub fn find_claude_binary(app_handle: &tauri::AppHandle) -> Result<String, String> {
    info!("Searching for claude binary...");

    // First check if we have a stored path and preference in the database
    if let Ok(app_data_dir) = app_handle.path().app_data_dir() {
        let db_path = app_data_dir.join("agents.db");
        if db_path.exists() {
            if let Ok(conn) = rusqlite::Connection::open(&db_path) {
                // Check for stored path first
                if let Ok(stored_path) = conn.query_row(
                    "SELECT value FROM app_settings WHERE key = 'claude_binary_path'",
                    [],
                    |row| row.get::<_, String>(0),
                ) {
                    info!("Found stored claude path in database: {}", stored_path);
                    
                    // Check if the path still exists
                    let path_buf = PathBuf::from(&stored_path);
                    if path_buf.exists() && path_buf.is_file() {
                        return Ok(stored_path);
                    } else {
                        warn!("Stored claude path no longer exists: {}", stored_path);
                    }
                }
                
                // Check user preference
                let preference = conn.query_row(
                    "SELECT value FROM app_settings WHERE key = 'claude_installation_preference'",
                    [],
                    |row| row.get::<_, String>(0),
                ).unwrap_or_else(|_| "system".to_string());
                
                info!("User preference for Claude installation: {}", preference);
            }
        }
    }

    // Discover all available system installations
    let installations = discover_system_installations();

    if installations.is_empty() {
        error!("Could not find claude binary in any location");
        return Err("Claude Code not found. Please ensure it's installed in one of these locations: PATH, /usr/local/bin, /opt/homebrew/bin, ~/.nvm/versions/node/*/bin, ~/.claude/local, ~/.local/bin".to_string());
    }

    // Log all found installations
    for installation in &installations {
        info!("Found Claude installation: {:?}", installation);
    }

    // Select the best installation (highest version)
    if let Some(best) = select_best_installation(installations) {
        info!(
            "Selected Claude installation: path={}, version={:?}, source={}",
            best.path, best.version, best.source
        );
        Ok(best.path)
    } else {
        Err("No valid Claude installation found".to_string())
    }
}

/// Discovers all available Claude installations and returns them for selection
/// This allows UI to show a version selector
pub fn discover_claude_installations() -> Vec<ClaudeInstallation> {
    info!("Discovering all Claude installations...");

    let mut installations = discover_system_installations();

    // Sort by version (highest first), then by source preference
    installations.sort_by(|a, b| {
        match (&a.version, &b.version) {
            (Some(v1), Some(v2)) => {
                // Compare versions in descending order (newest first)
                match compare_versions(v2, v1) {
                    Ordering::Equal => {
                        // If versions are equal, prefer by source
                        source_preference(a).cmp(&source_preference(b))
                    }
                    other => other,
                }
            }
            (Some(_), None) => Ordering::Less, // Version comes before no version
            (None, Some(_)) => Ordering::Greater,
            (None, None) => source_preference(a).cmp(&source_preference(b)),
        }
    });

    installations
}

/// Returns a preference score for installation sources (lower is better)
fn source_preference(installation: &ClaudeInstallation) -> u8 {
    match installation.source.as_str() {
        "which" => 1,
        "homebrew" => 2,
        "system" => 3,
        source if source.starts_with("nvm") => 4,
        "local-bin" => 5,
        "claude-local" => 6,
        "npm-global" => 7,
        "yarn" | "yarn-global" => 8,
        "bun" => 9,
        "node-modules" => 10,
        "home-bin" => 11,
        "PATH" => 12,
        _ => 13,
    }
}

/// Discovers all Claude installations on the system
fn discover_system_installations() -> Vec<ClaudeInstallation> {
    let mut installations = Vec::new();

    // 1. Try 'which' command first (now works in production)
    if let Some(installation) = try_which_command() {
        installations.push(installation);
    }

    // 2. Check NVM paths
    installations.extend(find_nvm_installations());

    // 3. Check standard paths
    installations.extend(find_standard_installations());

    // Remove duplicates by path
    let mut unique_paths = std::collections::HashSet::new();
    installations.retain(|install| unique_paths.insert(install.path.clone()));

    installations
}

/// Try using the 'which'/'where' command to find Claude
fn try_which_command() -> Option<ClaudeInstallation> {
    if cfg!(target_os = "windows") {
        try_where_command_windows()
    } else {
        try_which_command_unix()
    }
}

/// Try using the 'which' command to find Claude on Unix systems
fn try_which_command_unix() -> Option<ClaudeInstallation> {
    debug!("Trying 'which claude' to find binary...");

    match create_hidden_command("which").arg("claude").output() {
        Ok(output) if output.status.success() => {
            let output_str = String::from_utf8_lossy(&output.stdout).trim().to_string();

            if output_str.is_empty() {
                return None;
            }

            // Parse aliased output: "claude: aliased to /path/to/claude"
            let path = if output_str.starts_with("claude:") && output_str.contains("aliased to") {
                output_str
                    .split("aliased to")
                    .nth(1)
                    .map(|s| s.trim().to_string())
            } else {
                Some(output_str)
            }?;

            debug!("'which' found claude at: {}", path);

            // Verify the path exists
            if !PathBuf::from(&path).exists() {
                warn!("Path from 'which' does not exist: {}", path);
                return None;
            }

            // Get version
            let version = get_claude_version(&path).ok().flatten();

            Some(ClaudeInstallation {
                path,
                version,
                source: "which".to_string(),
                installation_type: InstallationType::System,
            })
        }
        _ => None,
    }
}

/// Try using the 'where' command to find Claude on Windows
fn try_where_command_windows() -> Option<ClaudeInstallation> {
    debug!("Trying 'where claude' to find binary on Windows...");

    // Try different Claude executable names on Windows
    let claude_names = ["claude.exe", "claude.cmd", "claude.bat", "claude"];
    
    for claude_name in &claude_names {
        // Use where.exe explicitly to avoid PowerShell's Where-Object alias
        // Try multiple approaches to ensure compatibility across all Windows environments
        let result = create_hidden_command("where.exe").arg(claude_name).output()
            .or_else(|_| create_hidden_command("where").arg(claude_name).output())
            .or_else(|_| {
                // Fallback: use cmd.exe /c where as last resort
                create_hidden_command("cmd.exe").args(["/c", "where", claude_name]).output()
            });
            
        match result {
            Ok(output) if output.status.success() => {
                let output_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                
                if output_str.is_empty() {
                    continue;
                }
                
                // 'where' command returns multiple paths, take the first one
                let path = output_str.lines().next()?.trim().to_string();
                
                debug!("'where' found claude at: {}", path);
                
                // Verify the path exists
                if !PathBuf::from(&path).exists() {
                    warn!("Path from 'where' does not exist: {}", path);
                    continue;
                }
                
                // Get version
                let version = get_claude_version(&path).ok().flatten();
                
                return Some(ClaudeInstallation {
                    path,
                    version,
                    source: "where".to_string(),
                    installation_type: InstallationType::System,
                });
            }
            _ => continue,
        }
    }
    
    None
}

/// Get user home directory, cross-platform
fn get_user_home() -> Option<String> {
    if cfg!(target_os = "windows") {
        std::env::var("USERPROFILE").ok()
    } else {
        std::env::var("HOME").ok()
    }
}

/// Find Claude installations in NVM directories
fn find_nvm_installations() -> Vec<ClaudeInstallation> {
    let mut installations = Vec::new();

    if let Some(home) = get_user_home() {
        let nvm_dirs = if cfg!(target_os = "windows") {
            // Windows NVM for Node.js structure
            vec![
                PathBuf::from(&home).join("AppData").join("Roaming").join("nvm"),
                PathBuf::from(&home).join(".nvm").join("versions").join("node"), // Unix-style NVM on Windows
            ]
        } else {
            vec![PathBuf::from(&home).join(".nvm").join("versions").join("node")]
        };

        for nvm_dir in nvm_dirs {
            debug!("Checking NVM directory: {:?}", nvm_dir);

            if let Ok(entries) = std::fs::read_dir(&nvm_dir) {
                for entry in entries.flatten() {
                    if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        let claude_paths = if cfg!(target_os = "windows") {
                            // Windows may have various executable formats
                            vec![
                                entry.path().join("claude.exe"),
                                entry.path().join("claude.cmd"),
                                entry.path().join("claude.bat"),
                                entry.path().join("claude"),
                                entry.path().join("bin").join("claude.exe"),
                                entry.path().join("bin").join("claude.cmd"),
                                entry.path().join("bin").join("claude"),
                            ]
                        } else {
                            vec![entry.path().join("bin").join("claude")]
                        };

                        for claude_path in claude_paths {
                            if claude_path.exists() && claude_path.is_file() {
                                let path_str = claude_path.to_string_lossy().to_string();
                                let node_version = entry.file_name().to_string_lossy().to_string();

                                debug!("Found Claude in NVM node {}: {}", node_version, path_str);

                                // Get Claude version
                                let version = get_claude_version(&path_str).ok().flatten();

                                installations.push(ClaudeInstallation {
                                    path: path_str,
                                    version,
                                    source: format!("nvm ({})", node_version),
                                    installation_type: InstallationType::System,
                                });
                                break; // Only add one claude per node version
                            }
                        }
                    }
                }
            }
        }
    }

    installations
}

/// Check standard installation paths
fn find_standard_installations() -> Vec<ClaudeInstallation> {
    let mut installations = Vec::new();

    // Platform-specific system paths
    let mut paths_to_check: Vec<(String, String)> = if cfg!(target_os = "windows") {
        // Windows system paths
        let mut windows_paths = Vec::new();
        
        // Check Program Files
        if let Ok(program_files) = std::env::var("PROGRAMFILES") {
            windows_paths.push((format!("{}\\Claude\\claude.exe", program_files), "system".to_string()));
            windows_paths.push((format!("{}\\Claude Code\\claude.exe", program_files), "system".to_string()));
        }
        
        // Check Program Files (x86)
        if let Ok(program_files_x86) = std::env::var("PROGRAMFILES(X86)") {
            windows_paths.push((format!("{}\\Claude\\claude.exe", program_files_x86), "system".to_string()));
            windows_paths.push((format!("{}\\Claude Code\\claude.exe", program_files_x86), "system".to_string()));
        }
        
        // Check LocalAppData for user-installed programs
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            windows_paths.push((format!("{}\\Programs\\Claude\\claude.exe", local_app_data), "local".to_string()));
            windows_paths.push((format!("{}\\Programs\\Claude Code\\claude.exe", local_app_data), "local".to_string()));
        }
        
        windows_paths
    } else {
        // Unix/Linux/macOS paths
        vec![
            ("/usr/local/bin/claude".to_string(), "system".to_string()),
            ("/opt/homebrew/bin/claude".to_string(), "homebrew".to_string()),
            ("/usr/bin/claude".to_string(), "system".to_string()),
            ("/bin/claude".to_string(), "system".to_string()),
        ]
    };

    // Also check user-specific paths
    if let Some(home) = get_user_home() {
        let user_paths = if cfg!(target_os = "windows") {
            // Windows user paths
            vec![
                // NPM global
                (format!("{}\\AppData\\Roaming\\npm\\claude.exe", home), "npm-global".to_string()),
                (format!("{}\\AppData\\Roaming\\npm\\claude.cmd", home), "npm-global".to_string()),
                (format!("{}\\AppData\\Roaming\\npm\\claude.bat", home), "npm-global".to_string()),
                // Yarn global
                (format!("{}\\AppData\\Local\\Yarn\\bin\\claude.exe", home), "yarn-global".to_string()),
                (format!("{}\\AppData\\Local\\Yarn\\bin\\claude.cmd", home), "yarn-global".to_string()),
                // Local bin
                (format!("{}\\bin\\claude.exe", home), "home-bin".to_string()),
                (format!("{}\\bin\\claude.cmd", home), "home-bin".to_string()),
                // Node modules
                (format!("{}\\node_modules\\.bin\\claude.exe", home), "node-modules".to_string()),
                (format!("{}\\node_modules\\.bin\\claude.cmd", home), "node-modules".to_string()),
                // Claude local
                (format!("{}\\.claude\\local\\claude.exe", home), "claude-local".to_string()),
                (format!("{}\\.claude\\local\\claude.cmd", home), "claude-local".to_string()),
            ]
        } else {
            // Unix/Linux/macOS user paths
            vec![
                (format!("{}/.claude/local/claude", home), "claude-local".to_string()),
                (format!("{}/.local/bin/claude", home), "local-bin".to_string()),
                (format!("{}/.npm-global/bin/claude", home), "npm-global".to_string()),
                (format!("{}/.yarn/bin/claude", home), "yarn".to_string()),
                (format!("{}/.bun/bin/claude", home), "bun".to_string()),
                (format!("{}/bin/claude", home), "home-bin".to_string()),
                (format!("{}/node_modules/.bin/claude", home), "node-modules".to_string()),
                (format!("{}/.config/yarn/global/node_modules/.bin/claude", home), "yarn-global".to_string()),
            ]
        };
        paths_to_check.extend(user_paths);
    }

    // Check each path
    for (path, source) in paths_to_check {
        let path_buf = PathBuf::from(&path);
        if path_buf.exists() && path_buf.is_file() {
            debug!("Found claude at standard path: {} ({})", path, source);

            // Get version
            let version = get_claude_version(&path).ok().flatten();

            installations.push(ClaudeInstallation {
                path,
                version,
                source,
                installation_type: InstallationType::System,
            });
        }
    }

    // Also check if claude is available in PATH (without full path)
    if let Ok(output) = create_hidden_command("claude").arg("--version").output() {
        if output.status.success() {
            debug!("claude is available in PATH");
            let version = extract_version_from_output(&output.stdout);

            installations.push(ClaudeInstallation {
                path: "claude".to_string(),
                version,
                source: "PATH".to_string(),
                installation_type: InstallationType::System,
            });
        }
    }

    installations
}

/// Get Claude version by running --version command
fn get_claude_version(path: &str) -> Result<Option<String>, String> {
    match create_hidden_command(path).arg("--version").output() {
        Ok(output) => {
            if output.status.success() {
                Ok(extract_version_from_output(&output.stdout))
            } else {
                Ok(None)
            }
        }
        Err(e) => {
            warn!("Failed to get version for {}: {}", path, e);
            Ok(None)
        }
    }
}

/// Extract version string from command output
fn extract_version_from_output(stdout: &[u8]) -> Option<String> {
    let output_str = String::from_utf8_lossy(stdout);
    
    // Debug log the raw output
    debug!("Raw version output: {:?}", output_str);
    
    // Use regex to directly extract version pattern (e.g., "1.0.41")
    // This pattern matches:
    // - One or more digits, followed by
    // - A dot, followed by
    // - One or more digits, followed by
    // - A dot, followed by
    // - One or more digits
    // - Optionally followed by pre-release/build metadata
    let version_regex = regex::Regex::new(r"(\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?(?:\+[a-zA-Z0-9.-]+)?)").ok()?;
    
    if let Some(captures) = version_regex.captures(&output_str) {
        if let Some(version_match) = captures.get(1) {
            let version = version_match.as_str().to_string();
            debug!("Extracted version: {:?}", version);
            return Some(version);
        }
    }
    
    debug!("No version found in output");
    None
}

/// Select the best installation based on version
fn select_best_installation(installations: Vec<ClaudeInstallation>) -> Option<ClaudeInstallation> {
    // In production builds, version information may not be retrievable because
    // spawning external processes can be restricted. We therefore no longer
    // discard installations that lack a detected version – the mere presence
    // of a readable binary on disk is enough to consider it valid. We still
    // prefer binaries with version information when it is available so that
    // in development builds we keep the previous behaviour of picking the
    // most recent version.
    installations.into_iter().max_by(|a, b| {
        match (&a.version, &b.version) {
            // If both have versions, compare them semantically.
            (Some(v1), Some(v2)) => compare_versions(v1, v2),
            // Prefer the entry that actually has version information.
            (Some(_), None) => Ordering::Greater,
            (None, Some(_)) => Ordering::Less,
            // Neither have version info: prefer the one that is not just
            // the bare "claude" lookup from PATH, because that may fail
            // at runtime if PATH is modified.
            (None, None) => {
                if a.path == "claude" && b.path != "claude" {
                    Ordering::Less
                } else if a.path != "claude" && b.path == "claude" {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                }
            }
        }
    })
}

/// Compare two version strings
fn compare_versions(a: &str, b: &str) -> Ordering {
    // Simple semantic version comparison
    let a_parts: Vec<u32> = a
        .split('.')
        .filter_map(|s| {
            // Handle versions like "1.0.17-beta" by taking only numeric part
            s.chars()
                .take_while(|c| c.is_numeric())
                .collect::<String>()
                .parse()
                .ok()
        })
        .collect();

    let b_parts: Vec<u32> = b
        .split('.')
        .filter_map(|s| {
            s.chars()
                .take_while(|c| c.is_numeric())
                .collect::<String>()
                .parse()
                .ok()
        })
        .collect();

    // Compare each part
    for i in 0..std::cmp::max(a_parts.len(), b_parts.len()) {
        let a_val = a_parts.get(i).unwrap_or(&0);
        let b_val = b_parts.get(i).unwrap_or(&0);
        match a_val.cmp(b_val) {
            Ordering::Equal => continue,
            other => return other,
        }
    }

    Ordering::Equal
}

/// Load environment variables from Claude settings.json file
fn load_claude_env_vars() -> HashMap<String, String> {
    let mut env_vars = HashMap::new();
    
    // Try to find Claude settings file
    if let Some(home) = get_user_home() {
        let settings_path = PathBuf::from(&home).join(".claude").join("settings.json");
        
        if settings_path.exists() {
            debug!("Loading Claude settings from: {:?}", settings_path);
            
            if let Ok(content) = std::fs::read_to_string(&settings_path) {
                if let Ok(settings) = serde_json::from_str::<serde_json::Value>(&content) {
                    // Extract env section
                    if let Some(env_section) = settings.get("env") {
                        if let Some(env_obj) = env_section.as_object() {
                            for (key, value) in env_obj {
                                if let Some(value_str) = value.as_str() {
                                    debug!("Loaded Claude env var: {}={}", key, value_str);
                                    env_vars.insert(key.clone(), value_str.to_string());
                                }
                            }
                        }
                    }
                } else {
                    warn!("Failed to parse Claude settings.json");
                }
            } else {
                warn!("Failed to read Claude settings.json");
            }
        } else {
            debug!("Claude settings.json not found at: {:?}", settings_path);
        }
    }
    
    env_vars
}

/// Helper function to create a Command with proper environment variables
/// This ensures commands like Claude can find Node.js and other dependencies
pub fn create_command_with_env(program: &str) -> Command {
    let mut cmd = create_hidden_command(program);
    
    info!("Creating command for: {}", program);

    // Load environment variables from Claude settings.json
    let claude_env_vars = load_claude_env_vars();
    
    // Apply Claude configuration environment variables first
    for (key, value) in &claude_env_vars {
        debug!("Setting Claude env var: {}={}", key, value);
        cmd.env(key, value);
    }

    // Inherit essential environment variables from parent process
    for (key, value) in std::env::vars() {
        // Pass through PATH and other essential environment variables
        let should_inherit = if cfg!(target_os = "windows") {
            // Windows-specific environment variables
            key == "PATH"
                || key == "USERPROFILE"
                || key == "USERNAME"
                || key == "COMPUTERNAME"
                || key == "TEMP"
                || key == "TMP"
                || key == "APPDATA"
                || key == "LOCALAPPDATA"
                || key == "PROGRAMFILES"
                || key == "PROGRAMFILES(X86)"
                || key == "SYSTEMROOT"
                || key == "NODE_PATH"
                || key == "NVM_HOME"
                || key == "NVM_SYMLINK"
                // Proxy variables
                || key == "HTTP_PROXY"
                || key == "HTTPS_PROXY"
                || key == "NO_PROXY"
                || key == "ALL_PROXY"
                // Claude/Anthropic API variables
                || key == "ANTHROPIC_API_KEY"
                || key == "ANTHROPIC_AUTH_TOKEN"
                || key == "ANTHROPIC_BASE_URL"
                || key == "CLAUDE_API_KEY"
                || key == "CLAUDE_CODE_VERBOSE"
        } else {
            // Unix/Linux/macOS environment variables
            key == "PATH"
                || key == "HOME"
                || key == "USER"
                || key == "SHELL"
                || key == "LANG"
                || key == "LC_ALL"
                || key.starts_with("LC_")
                || key == "NODE_PATH"
                || key == "NVM_DIR"
                || key == "NVM_BIN"
                || key == "HOMEBREW_PREFIX"
                || key == "HOMEBREW_CELLAR"
                // Proxy variables
                || key == "HTTP_PROXY"
                || key == "HTTPS_PROXY"
                || key == "NO_PROXY"
                || key == "ALL_PROXY"
                // Claude/Anthropic API variables
                || key == "ANTHROPIC_API_KEY"
                || key == "ANTHROPIC_AUTH_TOKEN"
                || key == "ANTHROPIC_BASE_URL"
                || key == "CLAUDE_API_KEY"
                || key == "CLAUDE_CODE_VERBOSE"
        };

        if should_inherit {
            debug!("Inheriting env var: {}={}", key, value);
            cmd.env(&key, &value);
        }
    }
    
    // Log proxy-related environment variables for debugging
    info!("Command will use proxy settings:");
    if let Ok(http_proxy) = std::env::var("HTTP_PROXY") {
        info!("  HTTP_PROXY={}", http_proxy);
    }
    if let Ok(https_proxy) = std::env::var("HTTPS_PROXY") {
        info!("  HTTPS_PROXY={}", https_proxy);
    }

    // Get the correct PATH separator for the platform
    let path_separator = if cfg!(target_os = "windows") { ";" } else { ":" };

    // Add NVM support if the program is in an NVM directory
    let nvm_pattern = if cfg!(target_os = "windows") {
        program.contains("\\AppData\\Roaming\\nvm\\") || program.contains("\\.nvm\\versions\\node\\")
    } else {
        program.contains("/.nvm/versions/node/")
    };
    
    if nvm_pattern {
        if let Some(node_bin_dir) = std::path::Path::new(program).parent() {
            // Ensure the Node.js bin directory is in PATH
            let current_path = std::env::var("PATH").unwrap_or_default();
            let node_bin_str = node_bin_dir.to_string_lossy();
            if !current_path.contains(&node_bin_str.as_ref()) {
                let new_path = format!("{}{}{}", node_bin_str, path_separator, current_path);
                debug!("Adding NVM bin directory to PATH: {}", node_bin_str);
                cmd.env("PATH", new_path);
            }
        }
    }
    
    // Add Homebrew support if the program is in a Homebrew directory (Unix only)
    if !cfg!(target_os = "windows") && (program.contains("/homebrew/") || program.contains("/opt/homebrew/")) {
        if let Some(program_dir) = std::path::Path::new(program).parent() {
            // Ensure the Homebrew bin directory is in PATH
            let current_path = std::env::var("PATH").unwrap_or_default();
            let homebrew_bin_str = program_dir.to_string_lossy();
            if !current_path.contains(&homebrew_bin_str.as_ref()) {
                let new_path = format!("{}{}{}", homebrew_bin_str, path_separator, current_path);
                debug!("Adding Homebrew bin directory to PATH: {}", homebrew_bin_str);
                cmd.env("PATH", new_path);
            }
        }
    }

    cmd
}
