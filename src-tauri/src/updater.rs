use crate::profile::Region;
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;

const REPOSITORY: &str = "https://github.com/kyrie25/wuwa-tappo-mac";
const API: &str = "https://api.github.com/repos/kyrie25/wuwa-tappo-mac/releases?per_page=100";
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;
const PINNED_CODESIGN_CERT_SHA1: &str = "2cac677447fe1ecb3737ffdd2746f996e363f44b";
const HANDOFF_WRITE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    numbers: [u64; 4],
    prerelease: Option<(String, u64)>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (&self.prerelease, &other.prerelease) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(left), Some(right)) => left.cmp(right),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Version {
    fn stable(numbers: [u64; 4]) -> Self {
        Self {
            numbers,
            prerelease: None,
        }
    }

    fn parse_component(part: &str) -> Option<u64> {
        if part.is_empty()
            || !part.bytes().all(|c| c.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        part.parse().ok()
    }

    fn parse(tag: &str) -> Option<Self> {
        let (base, rest) = tag.strip_prefix('v')?.split_once("-mac.")?;
        let (revision, prerelease) = match rest.split_once('-') {
            Some((rev, pre)) => {
                let (label, number) = pre.split_once('.')?;
                if label.is_empty()
                    || !label.as_bytes()[0].is_ascii_lowercase()
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return None;
                }
                (rev, Some((label.to_string(), Self::parse_component(number)?)))
            }
            None => (rest, None),
        };
        let parts = base.split('.').chain(std::iter::once(revision));
        let values: Vec<_> = parts.map(Self::parse_component).collect::<Option<_>>()?;
        Some(Self {
            numbers: values.try_into().ok()?,
            prerelease,
        })
    }

    fn is_stable(&self) -> bool {
        self.prerelease.is_none()
    }

    fn base(&self) -> String {
        format!("{}.{}.{}", self.numbers[0], self.numbers[1], self.numbers[2])
    }
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    state: String,
    size: u64,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    html_url: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AvailableRelease {
    version: String,
    notes: String,
    release_url: String,
    download_url: String,
    asset_name: String,
    can_install: bool,
    #[serde(skip)]
    package: Option<UpdatePackage>,
}

#[derive(Clone)]
struct UpdatePackage {
    url: String,
    signature_url: String,
    size: u64,
}

struct PreparedUpdate {
    version: String,
    update: tauri_plugin_updater::Update,
    bytes: Vec<u8>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Check {
    status: &'static str,
    current_version: Option<String>,
    resource_version: &'static str,
    release: Option<AvailableRelease>,
}

#[derive(Default)]
pub struct UpdaterState {
    latest: Mutex<Option<Check>>,
    prepared: Mutex<Option<PreparedUpdate>>,
}

pub fn build_info() -> serde_json::Value {
    serde_json::json!({
        "forkVersion": option_env!("WUWA_FORK_VERSION").map(|tag| tag.trim_start_matches('v')),
        "resourceVersion": env!("CARGO_PKG_VERSION"),
    })
}

fn os_version(value: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = value.trim().split('.').collect();
    if !(1..=3).contains(&parts.len()) {
        return None;
    }
    let mut result = [0; 3];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        result[index] = part.parse().ok()?;
    }
    Some(result)
}

fn minimum_os(release: &Release, version: &Version) -> Result<[u64; 3], String> {
    let marker = "<!-- wuwa-mac-minimum: ";
    let body = release.body.as_deref().unwrap_or("");
    if let Some((_, tail)) = body.split_once(marker) {
        let value = tail
            .split_once(" -->")
            .ok_or("Invalid minimum macOS release metadata")?
            .0;
        return os_version(value).ok_or("Invalid minimum macOS release metadata".into());
    }
    // These published legacy packages predate the metadata and require macOS 13.
    if version >= &Version::stable([1, 0, 3, 1]) && version <= &Version::stable([1, 0, 3, 3]) {
        return Ok([13, 0, 0]);
    }
    Err("The release does not declare its minimum macOS version. Open Wuwa Tappo’s Releases to check compatibility.".into())
}

fn select_release(
    releases: &[Release],
    current: Option<&str>,
    region: Region,
    arch: &str,
    os: &str,
) -> Result<Check, String> {
    let installed = current
        .map(|tag| Version::parse(tag).ok_or("Invalid installed app version"))
        .transpose()?;
    let mut result = Check {
        status: "noRelease",
        current_version: current.map(|v| v.trim_start_matches('v').into()),
        resource_version: env!("CARGO_PKG_VERSION"),
        release: None,
    };
    let Some((version, release)) = releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| Version::parse(&r.tag_name).filter(Version::is_stable).map(|v| (v, r)))
        .max_by(|(left, _), (right, _)| left.cmp(right))
    else {
        return Ok(result);
    };
    let release_url = format!("{REPOSITORY}/releases/tag/{}", release.tag_name);
    if release.html_url != release_url {
        return Err("Invalid Wuwa Tappo release URL".into());
    }
    result.status = if installed.as_ref().is_some_and(|v| &version <= v) {
        "upToDate"
    } else if installed.is_some() {
        "available"
    } else {
        "development"
    };
    // An equal/older release needs no downloadable compatible asset.
    if result.status == "upToDate" {
        return Ok(result);
    }
    if arch != "aarch64" {
        return Err("No Wuwa Tappo update package is available for this Mac architecture".into());
    }
    let minimum = minimum_os(release, &version)?;
    if os_version(os).ok_or("Could not determine this Mac’s macOS version")? < minimum {
        return Err(format!(
            "The latest release requires macOS {}.{} or later. This Mac runs {os}.",
            minimum[0], minimum[1]
        ));
    }
    let label = match region {
        Region::Cn => "CN",
        Region::Global => "Global",
    };
    let mut selected = None;
    for extension in ["dmg", "zip"] {
        let name = format!("WuwaTappo-{label}-Mac-{}-arm64.{extension}", version.base());
        let candidates: Vec<_> = release.assets.iter().filter(|a| a.name == name).collect();
        if candidates.len() > 1 {
            return Err("The release contains ambiguous Mac packages".into());
        }
        if let Some(asset) = candidates.first() {
            let url = format!("{REPOSITORY}/releases/download/{}/{name}", release.tag_name);
            if asset.state != "uploaded" || asset.size == 0 || asset.browser_download_url != url {
                return Err(
                    "The release’s Mac package is incomplete or has an invalid download URL".into(),
                );
            }
            selected = Some((*asset, url));
            break;
        }
    }
    let (asset, url) = selected.ok_or_else(|| format!("The latest release has no complete {label} Apple Silicon Mac package. Try again after publication finishes."))?;
    let package_name = format!("WuwaTappo-{label}-Mac-{}-arm64.app.tar.gz", version.base());
    let package = match (
        trusted_asset(release, &package_name)?,
        trusted_asset(release, &format!("{package_name}.sig"))?,
    ) {
        (Some(package), Some(signature)) if package.size <= MAX_PACKAGE_BYTES && signature.size <= 16 * 1024 => Some(UpdatePackage {
            url: package.browser_download_url.clone(), signature_url: signature.browser_download_url.clone(), size: package.size,
        }),
        (None, None) if version <= Version::stable([1, 0, 3, 4]) => None,
        _ => return Err("The release’s signed updater package is missing or incomplete. Try again after publication finishes.".into()),
    };
    result.release = Some(AvailableRelease {
        version: release.tag_name.trim_start_matches('v').into(),
        notes: release
            .body
            .as_deref()
            .unwrap_or("No release notes were provided.")
            .lines()
            .filter(|line| !line.starts_with("<!-- wuwa-mac-minimum:"))
            .collect::<Vec<_>>()
            .join("\n"),
        release_url,
        download_url: url,
        asset_name: asset.name.clone(),
        can_install: installed.is_some() && package.is_some(),
        package,
    });
    Ok(result)
}

fn trusted_asset<'a>(release: &'a Release, name: &str) -> Result<Option<&'a Asset>, String> {
    let assets: Vec<_> = release.assets.iter().filter(|a| a.name == name).collect();
    if assets.len() > 1 {
        return Err("The release contains ambiguous updater packages".into());
    }
    let Some(asset) = assets.first() else {
        return Ok(None);
    };
    let expected = format!("{REPOSITORY}/releases/download/{}/{name}", release.tag_name);
    if asset.state != "uploaded" || asset.size == 0 || asset.browser_download_url != expected {
        return Err("The release’s updater package is incomplete or has an invalid URL".into());
    }
    Ok(Some(asset))
}

fn http_error(status: u16) -> String {
    match status {
        403 | 429 => {
            "GitHub denied the update check or its rate limit was reached. Try again later.".into()
        }
        _ => format!("Could not check for updates (HTTP {status}). Try again later."),
    }
}

fn fetch_releases() -> Result<Vec<Release>, String> {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "Could not initialize the update check")?
        .get(API)
        .header("User-Agent", "wuwa-tappo-mac")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|_| "Could not reach GitHub. Check your connection and try again.")?;
    if !response.status().is_success() {
        return Err(http_error(response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read GitHub’s release response")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("GitHub’s release response exceeds the size limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "GitHub returned invalid release metadata".into())
}

pub fn check(app: &AppHandle) -> Result<serde_json::Value, String> {
    let state = app.state::<UpdaterState>();
    let mut latest = state
        .latest
        .try_lock()
        .map_err(|_| "An update check is already in progress. Try again shortly.")?;
    *latest = None;
    *state
        .prepared
        .lock()
        .map_err(|_| "Update state lock failed")? = None;
    let releases = fetch_releases()?;
    let result = select_release(
        &releases,
        option_env!("WUWA_FORK_VERSION"),
        Region::from_app(app),
        std::env::consts::ARCH,
        &crate::system::system_version()?,
    )?;
    *latest = Some(result.clone());
    serde_json::to_value(result).map_err(|e| e.to_string())
}

pub fn open(app: &AppHandle, action: &str, version: &str) -> Result<serde_json::Value, String> {
    let state = app.state::<UpdaterState>();
    let latest = state
        .latest
        .try_lock()
        .map_err(|_| "An update check is in progress")?;
    let release = latest
        .as_ref()
        .and_then(|c| c.release.as_ref())
        .ok_or("Check for an update before opening its download")?;
    if release.version != version {
        return Err(
            "Update information changed. Check for Updates again before downloading.".into(),
        );
    }
    let url = match action {
        "download" => &release.download_url,
        "notes" => &release.release_url,
        _ => return Err("Unknown update action".into()),
    };
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|_| "Could not open the update link in your browser")?;
    Ok(serde_json::Value::Null)
}

pub(crate) fn public_key(region: Region) -> &'static str {
    match region {
        Region::Cn => include_str!("../updater-cn.pub").trim(),
        Region::Global => include_str!("../updater-global.pub").trim(),
    }
}

fn package_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5
                && url.scheme() == "https"
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("Untrusted update redirect")
            }
        }))
        .build()
        .map_err(|_| "Could not initialize the update download".into())
}

fn read_package(
    mut response: impl Read,
    expected: u64,
    mut progress: impl FnMut(u64),
) -> Result<Vec<u8>, String> {
    if expected == 0 || expected > MAX_PACKAGE_BYTES {
        return Err("Invalid updater package size".into());
    }
    let mut bytes = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = response
            .read(&mut buffer)
            .map_err(|_| "The update download was interrupted. Try again.")?;
        if count == 0 {
            break;
        }
        if bytes.len() as u64 + count as u64 > expected {
            return Err("The update package exceeds its declared size".into());
        }
        bytes.extend_from_slice(&buffer[..count]);
        progress(bytes.len() as u64);
    }
    if bytes.len() as u64 != expected {
        return Err("The update download is incomplete. Try again.".into());
    }
    Ok(bytes)
}

pub fn download(app: &AppHandle, version: &str) -> Result<serde_json::Value, String> {
    let state = app.state::<UpdaterState>();
    // Keep discovery/browser actions serialized with preparation and installation.
    let latest = state
        .latest
        .try_lock()
        .map_err(|_| "An update operation is already in progress")?;
    let release = latest
        .as_ref()
        .and_then(|c| c.release.as_ref())
        .filter(|r| r.version == version && r.can_install)
        .ok_or("Check for a newer signed update before installing")?;
    *state
        .prepared
        .lock()
        .map_err(|_| "Update state lock failed")? = None;
    let package = release
        .package
        .as_ref()
        .ok_or("No signed updater package is available")?;
    let client = package_client()?;
    let signature = client
        .get(&package.signature_url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|_| "Could not download the update signature. Try again.")?;
    let mut signature_text = String::new();
    signature
        .take(16 * 1024 + 1)
        .read_to_string(&mut signature_text)
        .map_err(|_| "Invalid update signature")?;
    if signature_text.len() > 16 * 1024 {
        return Err("Update signature exceeds the size limit".into());
    }
    let metadata = serde_json::json!({"version": version, "url": package.url, "signature": signature_text.trim()});
    // Fork versions use their own four-component comparator, rather than Cargo's resource version.
    // restore_update requires the signature to bind the announced version as well as the bytes.
    let update = app
        .updater_builder()
        .pubkey(public_key(Region::from_app(app)))
        .version_comparator(|_, _| true)
        .build()
        .map_err(|e| e.to_string())?
        .restore_update(metadata)
        .map_err(|e| e.to_string())?
        .ok_or("No installable update")?;
    let response = client
        .get(&package.url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|_| {
            "Could not download the update package. Check your connection and try again."
        })?;
    let mut last = std::time::Instant::now() - Duration::from_secs(1);
    let bytes = read_package(response, package.size, |downloaded| {
        if last.elapsed() >= Duration::from_millis(100) || downloaded == package.size {
            let _ = app.emit(
                "mac-update-progress",
                serde_json::json!({"version":version,"downloaded":downloaded,"total":package.size}),
            );
            last = std::time::Instant::now();
        }
    })?;
    update
        .verify(&bytes)
        .map_err(|e| format!("Update signature or version verification failed: {e}"))?;
    *state
        .prepared
        .lock()
        .map_err(|_| "Update state lock failed")? = Some(PreparedUpdate {
        version: version.into(),
        update,
        bytes,
    });
    Ok(serde_json::Value::Null)
}

fn bundle_root_from_binary(binary: &Path) -> Option<PathBuf> {
    let macos = binary.parent()?;
    if macos.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents = macos.parent()?;
    if contents.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    Some(contents.parent()?.to_path_buf())
}

fn read_plist_string(plist: &Path, key: &str) -> Result<String, String> {
    let output = Command::new("/usr/libexec/PlistBuddy")
        .arg("-c")
        .arg(format!("Print :{key}"))
        .arg(plist)
        .output()
        .map_err(|_| format!("Could not read {key} from updated app Info.plist"))?;
    if !output.status.success() {
        return Err(format!("Updated app Info.plist is missing {key}"));
    }
    let value = String::from_utf8(output.stdout)
        .map_err(|_| format!("Invalid UTF-8 for {key} in updated app Info.plist"))?
        .trim()
        .to_owned();
    if value.is_empty() {
        return Err(format!("Empty {key} in updated app Info.plist"));
    }
    Ok(value)
}

fn verify_installed_bundle_for_handoff(
    app_bundle: &Path,
    expected_identifier: &str,
    require_signed_cert: bool,
) -> Result<PathBuf, String> {
    let plist = app_bundle.join("Contents/Info.plist");
    let identifier = read_plist_string(&plist, "CFBundleIdentifier")?;
    if identifier != expected_identifier {
        return Err("Updated app bundle identifier does not match this region".into());
    }
    let executable_name = read_plist_string(&plist, "CFBundleExecutable")?;
    if executable_name.contains('/') || matches!(executable_name.as_str(), "." | "..") {
        return Err("Updated app executable name is invalid".into());
    }
    let executable = app_bundle.join("Contents/MacOS").join(&executable_name);
    if !executable.is_file() {
        return Err("Updated app executable is missing".into());
    }
    if require_signed_cert {
        let requirement = format!(
            "=identifier \"{expected_identifier}\" and certificate leaf = H\"{PINNED_CODESIGN_CERT_SHA1}\""
        );
        let status = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R", &requirement])
            .arg(app_bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| "Could not run codesign verification on updated app".to_owned())?;
        if !status.success() {
            return Err("Updated app did not satisfy the pinned signing requirement".into());
        }
    }
    Ok(executable)
}

fn spawn_with_session_handoff(
    executable: &Path,
    forwarded_args: &[OsString],
    handoff_bytes: &[u8],
) -> Result<(), String> {
    let mut child = Command::new(executable)
        .args(forwarded_args)
        .arg(crate::session::UPDATE_HANDOFF_ARG)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not launch updated app: {e}"))?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err("Could not open update session handoff pipe".into());
    };
    let payload = handoff_bytes.to_vec();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = stdin
            .write_all(&payload)
            .and_then(|()| stdin.flush())
            .map_err(|e| e.to_string());
        drop(stdin);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(HANDOFF_WRITE_TIMEOUT) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("Could not write update session handoff: {error}")),
        Err(_) => Err("Timed out delivering update session handoff".into()),
    }
}

pub fn install(app: &AppHandle, version: &str) -> Result<serde_json::Value, String> {
    let state = app.state::<UpdaterState>();
    let _latest = state
        .latest
        .try_lock()
        .map_err(|_| "An update operation is already in progress")?;
    let prepared = state
        .prepared
        .lock()
        .map_err(|_| "Update state lock failed")?
        .take()
        .filter(|p| p.version == version)
        .ok_or("Download and verify this update before installing")?;
    // Capture bundle path and live durable session before install swaps the app bundle.
    let current_binary = tauri::process::current_binary(&app.env()).ok();
    let handoff_bytes = app
        .try_state::<crate::session::SessionStore>()
        .and_then(|store| store.durable_handoff_bytes().ok().flatten());
    prepared.update.install(&prepared.bytes).map_err(|e| format!("Could not install the update: {e}. The app will remain open; you can retry or use the manual download."))?;
    if let (Some(binary), Some(bytes)) = (current_binary.as_deref(), handoff_bytes.as_deref()) {
        if let Some(bundle) = bundle_root_from_binary(binary) {
            let require_signed = option_env!("WUWA_FORK_VERSION").is_some();
            match verify_installed_bundle_for_handoff(
                &bundle,
                &app.config().identifier,
                require_signed,
            ) {
                Ok(new_executable) => {
                    let forwarded_args: Vec<OsString> = app
                        .env()
                        .args_os
                        .iter()
                        .skip(1)
                        .filter(|arg| arg.as_os_str() != OsStr::new(crate::session::UPDATE_HANDOFF_ARG))
                        .cloned()
                        .collect();
                    match spawn_with_session_handoff(&new_executable, &forwarded_args, bytes) {
                        Ok(()) => std::process::exit(0),
                        Err(error) => eprintln!("Update session handoff skipped: {error}"),
                    }
                }
                Err(error) => eprintln!("Update session handoff verification failed: {error}"),
            }
        }
    }
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str) -> Release {
        let base = Version::parse(tag).unwrap().base();
        let assets: Vec<_> = ["CN", "Global"].into_iter().flat_map(|region| ["dmg", "zip", "app.tar.gz", "app.tar.gz.sig"].map(move |ext| (region, ext)))
            .map(|(region, ext)| {
                let name = format!("WuwaTappo-{region}-Mac-{base}-arm64.{ext}");
                json!({"browser_download_url":format!("{REPOSITORY}/releases/download/{tag}/{name}"),"name":name,"state":"uploaded","size":123})
            }).collect();
        serde_json::from_value(json!({"tag_name":tag,"draft":false,"prerelease":false,
            "html_url":format!("{REPOSITORY}/releases/tag/{tag}"),"body":"<!-- wuwa-mac-minimum: 13.0 -->\nRelease notes", "assets":assets})).unwrap()
    }

    fn check(releases: &[Release], current: Option<&str>, region: Region) -> Result<Check, String> {
        select_release(releases, current, region, "aarch64", "13.6.1")
    }

    #[test]
    fn numeric_fork_version_ordering_and_invalid_versions() {
        assert!(Version::parse("v1.0.3-mac.10") > Version::parse("v1.0.3-mac.9"));
        assert!(Version::parse("v1.0.4-mac.1") > Version::parse("v1.0.3-mac.99"));
        for value in [
            "1.0.3",
            "v1.0.3",
            "v1.0.3-mac.01",
            "v1.0.3-mac.-1",
            "v1.0.3-mac.3-dev",
            "v1.0.3-mac.3-beta.01",
            "v1.0.3-mac.3-BETA.1",
            "v1.0.3-mac.3-beta-.1",
            "v1.0.3.4-mac.1",
            "v1.0.3-mac.18446744073709551616",
        ] {
            assert!(Version::parse(value).is_none(), "{value}");
        }
        assert!(Version::parse("v1.0.6-mac.4").unwrap() < Version::parse("v1.0.6-mac.5-alpha.1").unwrap());
        assert!(Version::parse("v1.0.6-mac.5-alpha.1").unwrap() < Version::parse("v1.0.6-mac.5-beta.1").unwrap());
        assert!(Version::parse("v1.0.6-mac.5-beta.1").unwrap() < Version::parse("v1.0.6-mac.5-beta.2").unwrap());
        assert!(Version::parse("v1.0.6-mac.5-beta.2").unwrap() < Version::parse("v1.0.6-mac.5-rc.1").unwrap());
        assert!(Version::parse("v1.0.6-mac.5-rc.1").unwrap() < Version::parse("v1.0.6-mac.5").unwrap());
    }

    #[test]
    fn prerelease_builds_ignore_other_prereleases_and_upgrade_to_matching_stable() {
        let releases = vec![release("v1.0.6-mac.4"), release("v1.0.6-mac.5-beta.1")];
        // Even if GitHub prerelease flag is unset, a prerelease tag is excluded from stable discovery.
        let stable_check = check(&releases, Some("v1.0.6-mac.4"), Region::Global).unwrap();
        assert_eq!(stable_check.status, "upToDate");
        let beta_on_older_stable = check(&[release("v1.0.6-mac.4")], Some("v1.0.6-mac.5-beta.1"), Region::Global).unwrap();
        assert_eq!(beta_on_older_stable.status, "upToDate");
        let beta_to_stable = check(&[release("v1.0.6-mac.5")], Some("v1.0.6-mac.5-beta.1"), Region::Global).unwrap();
        assert_eq!(beta_to_stable.status, "available");
        assert!(beta_to_stable.release.unwrap().can_install);
    }

    #[test]
    fn selects_correct_region_and_prefers_dmg_with_safe_zip_fallback() {
        for (region, label) in [(Region::Cn, "CN"), (Region::Global, "Global")] {
            let mut releases = vec![release("v1.0.3-mac.4")];
            let result = check(&releases, Some("v1.0.3-mac.3"), region).unwrap();
            assert_eq!(result.status, "available");
            assert_eq!(result.current_version.as_deref(), Some("1.0.3-mac.3"));
            let update = result.release.unwrap();
            assert_eq!(
                update.asset_name,
                format!("WuwaTappo-{label}-Mac-1.0.3-arm64.dmg")
            );
            assert!(!update.notes.contains("wuwa-mac-minimum"));
            releases[0].assets.retain(|a| !a.name.ends_with(".dmg"));
            assert!(check(&releases, Some("v1.0.3-mac.3"), region)
                .unwrap()
                .release
                .unwrap()
                .asset_name
                .ends_with(".zip"));
        }
    }

    #[test]
    fn stable_release_selection_is_numeric_and_development_never_claims_up_to_date() {
        let mut releases = vec![
            release("v1.0.3-mac.9"),
            release("v1.0.3-mac.10"),
            release("v2.0.0-mac.1"),
            release("v3.0.0-mac.1"),
        ];
        releases[2].draft = true;
        releases[3].prerelease = true;
        let result = check(&releases, None, Region::Cn).unwrap();
        assert_eq!(result.status, "development");
        assert_eq!(result.release.unwrap().version, "1.0.3-mac.10");
        for current in ["v1.0.3-mac.10", "v1.0.3-mac.11", "v1.0.4-mac.1"] {
            assert_eq!(
                check(&releases, Some(current), Region::Cn).unwrap().status,
                "upToDate"
            );
        }
        assert_eq!(
            check(&[], Some("v1.0.3-mac.3"), Region::Cn).unwrap().status,
            "noRelease"
        );
        assert_eq!(
            check(&releases[2..], None, Region::Cn).unwrap().status,
            "noRelease"
        );
    }

    #[test]
    fn incomplete_wrong_region_windows_and_untrusted_urls_cannot_be_updates() {
        let mut r = release("v1.0.3-mac.4");
        r.assets.retain(|a| a.name.contains("Global"));
        assert!(check(&[r], Some("v1.0.3-mac.3"), Region::Cn).is_err());
        for mutate in [0, 1, 2, 3, 4] {
            let mut r = release("v1.0.3-mac.4");
            r.assets
                .retain(|a| a.name.contains("CN") && a.name.ends_with(".dmg"));
            match mutate {
                0 => r.assets[0].browser_download_url = "https://evil.example/setup.exe".into(),
                1 => r.assets[0].name = "setup.exe".into(),
                2 => r.assets[0].state = "starter".into(),
                3 => r.assets[0].size = 0,
                _ => r.html_url = "https://github.com/other/repo/releases/tag/v1.0.3-mac.4".into(),
            }
            assert!(check(&[r], Some("v1.0.3-mac.3"), Region::Cn).is_err());
        }
        let mut r = release("v1.0.3-mac.4");
        r.assets.push(serde_json::from_value(json!({"name":r.assets[0].name,"browser_download_url":r.assets[0].browser_download_url,"state":"uploaded","size":1})).unwrap());
        assert!(check(&[r], None, Region::Cn).is_err());
    }

    #[test]
    fn architecture_os_and_missing_minimum_metadata_are_explicit_failures() {
        assert!(select_release(
            &[release("v1.0.3-mac.4")],
            None,
            Region::Cn,
            "x86_64",
            "13.0"
        )
        .is_err());
        for os in ["12.7.1", "unknown"] {
            assert!(
                select_release(&[release("v1.0.3-mac.4")], None, Region::Cn, "aarch64", os)
                    .is_err()
            );
        }
        let mut r = release("v1.0.4-mac.1");
        r.body = Some("<!-- wuwa-mac-minimum: 14.1 -->".into());
        assert!(check(&[r], None, Region::Cn).is_err());
        let mut r = release("v1.0.3-mac.4");
        r.body = None;
        assert!(check(&[r], None, Region::Cn).is_err());
        let mut r = release("v1.0.3-mac.3");
        r.body = None;
        assert!(check(&[r], None, Region::Cn).is_ok());
        assert!(serde_json::from_str::<Vec<Release>>("{\"message\":\"rate limited\"}").is_err());
        assert!(serde_json::from_str::<Vec<Release>>("[{\"tag_name\":\"v1.0.3-mac.4\"}]").is_err());
        assert!(http_error(403).contains("rate limit"));
        assert!(http_error(429).contains("rate limit"));
        assert!(http_error(500).contains("HTTP 500"));
    }
    #[test]
    fn automatic_updates_require_a_complete_matching_signed_package() {
        for region in [Region::Cn, Region::Global] {
            let result = check(&[release("v1.0.3-mac.5")], Some("v1.0.3-mac.4"), region).unwrap();
            assert!(result.release.unwrap().can_install);
            assert!(
                !check(&[release("v1.0.3-mac.5")], None, region)
                    .unwrap()
                    .release
                    .unwrap()
                    .can_install
            );
        }
        for mutation in 0..5 {
            let mut r = release("v1.0.3-mac.5");
            let i = r
                .assets
                .iter()
                .position(|a| a.name.contains("CN") && a.name.ends_with(".sig"))
                .unwrap();
            match mutation {
                0 => {
                    r.assets.remove(i);
                }
                1 => {
                    r.assets[i].browser_download_url =
                        "https://github.com/other/repo/update.sig".into()
                }
                2 => r.assets[i].size = 0,
                3 => r.assets[i].size = 16385,
                _ => r.assets[i].state = "starter".into(),
            }
            assert!(check(&[r], Some("v1.0.3-mac.4"), Region::Cn).is_err());
        }
        let mut legacy = release("v1.0.3-mac.4");
        legacy.assets.retain(|a| !a.name.contains("app.tar.gz"));
        assert!(
            !check(&[legacy], Some("v1.0.3-mac.3"), Region::Cn)
                .unwrap()
                .release
                .unwrap()
                .can_install
        );
        assert_ne!(public_key(Region::Cn), public_key(Region::Global));
    }

    #[test]
    fn package_download_requires_exact_bounded_bytes() {
        assert_eq!(read_package(&b"abc"[..], 3, |_| {}).unwrap(), b"abc");
        assert!(read_package(&b"abc"[..], 2, |_| {}).is_err());
        assert!(read_package(&b"ab"[..], 3, |_| {}).is_err());
        assert!(read_package(&b""[..], 0, |_| {}).is_err());
        assert!(read_package(&b""[..], MAX_PACKAGE_BYTES + 1, |_| {}).is_err());
    }

    #[test]
    fn real_updater_verifies_bytes_region_key_and_signed_fork_version() {
        use tauri_plugin_updater::UpdaterExt;
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().plugins.0.insert(
            "updater".into(),
            json!({"pubkey":"","requireSignedVersion":true,"endpoints":[API]}),
        );
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context)
            .unwrap();
        let payload = include_bytes!("../../tests/fixtures/updates/payload.txt");
        let signature = include_str!("../../tests/fixtures/updates/payload.txt.sig").trim();
        let fixture_key = include_str!("../../tests/fixtures/updates/test.pub").trim();
        for (key, version, valid) in [
            (fixture_key, "1.0.3-mac.5", true),
            (fixture_key, "1.0.3-mac.6", false),
            (public_key(Region::Cn), "1.0.3-mac.5", false),
        ] {
            let update = app.updater_builder().pubkey(key).version_comparator(|_, _| true)
                .executable_path("/tmp/Wuwa Test.app/Contents/MacOS/test").build().unwrap()
                .restore_update(json!({"version":version,"url":"https://github.com/kyrie25/wuwa-tappo-mac/test.tar.gz","signature":signature})).unwrap().unwrap();
            assert_eq!(update.verify(payload).is_ok(), valid);
            assert!(update.verify(b"tampered update").is_err());
        }
    }
    #[test]
    fn signed_archive_replaces_only_the_isolated_app_and_tampering_preserves_it() {
        use std::os::unix::fs::PermissionsExt;
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context
            .config_mut()
            .plugins
            .0
            .insert("updater".into(), json!({"pubkey":"","endpoints":[API]}));
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(context)
            .unwrap();
        let root = std::env::temp_dir().join(format!(
            "wuwa-update-install-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bundle = root.join("Wuwa Update Test.app");
        let executable = bundle.join("Contents/MacOS/test");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "old test app").unwrap();
        let data = root.join("counters-and-session-sentinel");
        std::fs::write(&data, "preserve user data").unwrap();
        let update = app.updater_builder().pubkey(include_str!("../../tests/fixtures/updates/test.pub").trim())
            .version_comparator(|_, _| true).executable_path(&executable).build().unwrap()
            .restore_update(json!({"version":"1.0.3-mac.5","url":"https://github.com/kyrie25/wuwa-tappo-mac/test.tar.gz","signature":include_str!("../../tests/fixtures/updates/test.app.tar.gz.sig").trim()})).unwrap().unwrap();
        assert!(update.install(b"tampered archive").is_err());
        assert_eq!(
            std::fs::read_to_string(&executable).unwrap(),
            "old test app"
        );
        update
            .install(include_bytes!(
                "../../tests/fixtures/updates/test.app.tar.gz"
            ))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&executable).unwrap(),
            "new test app\n"
        );
        assert_eq!(
            std::fs::read_to_string(&data).unwrap(),
            "preserve user data"
        );
        assert_eq!(
            std::fs::metadata(&bundle).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_codesign_fingerprint_matches_committed_certificate() {
        let cert_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("codesign.pem");
        let output = Command::new("/usr/bin/openssl")
            .args(["x509", "-in"])
            .arg(&cert_path)
            .args(["-noout", "-fingerprint", "-sha1"])
            .output()
            .expect("openssl should read src-tauri/codesign.pem");
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let actual: String = text
            .split_once('=')
            .unwrap()
            .1
            .trim()
            .replace(':', "")
            .to_ascii_lowercase();
        assert_eq!(actual, PINNED_CODESIGN_CERT_SHA1);
    }

    #[test]
    fn handoff_verification_checks_bundle_identity_and_delivers_payload_over_stdin_pipe() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "wuwa-handoff-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bundle = root.join("Wuwa Tappo.app");
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let plist = bundle.join("Contents/Info.plist");
        std::fs::write(
            &plist,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.github.kyrie25.wuwatappo.global.mac</string>
<key>CFBundleExecutable</key><string>receiver</string>
</dict></plist>"#,
        )
        .unwrap();
        let out_file = root.join("received.txt");
        let exe = macos.join("receiver");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\nprintf '%s|' \"$*\" > \"{}\"\ncat >> \"{}\"\n",
                out_file.display(),
                out_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(bundle_root_from_binary(&exe).as_deref(), Some(bundle.as_path()));
        // Wrong region identifier is rejected.
        assert!(verify_installed_bundle_for_handoff(
            &bundle,
            "io.github.kyrie25.wuwatappo.cn.mac",
            false
        )
        .is_err());
        // Unsigned script fails strict certificate verification when required.
        assert!(verify_installed_bundle_for_handoff(
            &bundle,
            "io.github.kyrie25.wuwatappo.global.mac",
            true
        )
        .is_err());
        // Matching bundle succeeds in non-release check and receives stdin pipe bytes.
        let verified = verify_installed_bundle_for_handoff(
            &bundle,
            "io.github.kyrie25.wuwatappo.global.mac",
            false,
        )
        .unwrap();
        assert_eq!(verified, exe);
        spawn_with_session_handoff(&verified, &[], b"synthetic-handoff-bytes").unwrap();
        // Wait briefly for the shell child to finish flushing received.txt.
        for _ in 0..50 {
            if let Ok(content) = std::fs::read_to_string(&out_file) {
                if content.ends_with("synthetic-handoff-bytes") {
                    assert_eq!(
                        content,
                        format!("{}|synthetic-handoff-bytes", crate::session::UPDATE_HANDOFF_ARG)
                    );
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("handoff child did not receive expected stdin payload");
    }
}
