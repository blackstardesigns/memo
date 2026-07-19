# Installer for memo — Windows
#
# One-line install (run in PowerShell):
#   irm https://raw.githubusercontent.com/blackstardesigns/memo/main/install.ps1 | iex
#
# To install the latest pre-release (rc / alpha / beta):
#   $env:MEMO_INSTALL_PRE = '1'; irm https://raw.githubusercontent.com/blackstardesigns/memo/main/install.ps1 | iex
#
# What it does (mirrors the macOS/Linux install.sh experience):
#   1. Downloads the latest prebuilt memo.exe from GitHub Releases (verified).
#   2. Installs it to %LOCALAPPDATA%\Programs\memo (no administrator rights needed).
#   3. Adds the install directory to your user PATH.
#   4. Sets up the local AI backend (Ollama): offers to install it, writes a
#      default config, and optionally pre-downloads the default model.

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 (the default on Windows 10/11) negotiates TLS 1.0/1.1 by
# default, which GitHub rejects — so every download would fail with an obscure
# "Could not create SSL/TLS secure channel". Force TLS 1.2 (and 1.3 where the
# runtime knows it) before any web request. Also silence the progress UI, which
# otherwise makes Invoke-WebRequest downloads 10-50x slower on 5.1.
try {
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch { }
$ProgressPreference = 'SilentlyContinue'

$Repo               = 'blackstardesigns/memo'
$GhBase             = "https://github.com/$Repo"
$Target             = 'x86_64-pc-windows-msvc'
$InstallDir         = "$env:LOCALAPPDATA\Programs\memo"
$OllamaDefaultModel = 'qwen2.5:0.5b'

function Write-Info  ($msg) { Write-Host " > $msg"  -ForegroundColor Cyan }
function Write-Ok    ($msg) { Write-Host " + $msg"  -ForegroundColor Green }
function Write-Warn  ($msg) { Write-Host " ! $msg"  -ForegroundColor Yellow }
function Write-Fatal ($msg) { Write-Host " x $msg"  -ForegroundColor Red; exit 1 }

# ── banner (pure ASCII so it renders under any console / encoding) ─────────────
function Show-Banner {
    Write-Host ''
    Write-Host '   #   # ##### #   #  ### ' -ForegroundColor Cyan
    Write-Host '   ## ## #     ## ## #   #' -ForegroundColor Cyan
    Write-Host '   # # # ####  # # # #   #' -ForegroundColor DarkCyan
    Write-Host '   #   # #     #   # #   #' -ForegroundColor Blue
    Write-Host '   #   # ##### #   #  ### ' -ForegroundColor Blue
    Write-Host '   local-first notes, refined by AI on your machine' -ForegroundColor DarkGray
    Write-Host ''
}

# ── summary box (ASCII border, padded so the right edge always lines up) ───────
# Rows mirror install.sh's summary so the shortcuts match across platforms.
function Show-Summary ($version) {
    $w   = 50
    $bar = '+' + ('-' * $w) + '+'
    $rows = @(
        "memo $version is installed and ready."
        ''
        'launch          memo'
        'new note        n'
        'open note       o  or  Enter'
        'search          /'
        'AI refine       Ctrl+R'
        'custom prompt   Ctrl+P'
        'save            Ctrl+S'
        'edit title      Ctrl+T'
        'toggle refined  Tab'
        'dictation       hold  F5  (double-press: live)'
        'help / keys     Ctrl+H'
    )
    Write-Host ''
    Write-Host "   $bar" -ForegroundColor Green
    foreach ($r in $rows) {
        Write-Host '   |' -ForegroundColor Green -NoNewline
        Write-Host (' ' + $r.PadRight($w - 2) + ' ') -NoNewline
        Write-Host '|' -ForegroundColor Green
    }
    Write-Host "   $bar" -ForegroundColor Green
    Write-Host ''
}

# Yes/no prompt that proceeds automatically when running non-interactively
# (CI / no console), matching install.sh's ask().
function Confirm-Yes ($question, $defaultYes = $true) {
    $hint = if ($defaultYes) { '[Y/n]' } else { '[y/N]' }
    if (-not [Environment]::UserInteractive) { return $defaultYes }
    try {
        $ans = Read-Host "   $question $hint"
    } catch {
        return $defaultYes
    }
    if ($ans -match '^\s*[Yy]') { return $true }
    if ($ans -match '^\s*[Nn]') { return $false }
    return $defaultYes
}

# ── welcome ───────────────────────────────────────────────────────────────────
Show-Banner
Write-Info 'A keyboard-driven note-taker that refines your notes with a local AI.'
Write-Info 'Target: Windows (x86_64) — AI refinement runs through Ollama.'
Write-Host ''
# Interactive: default No ([y/N]) so Enter alone doesn't install.
# Non-interactive (CI, no console): proceed, matching install.sh.
if ([Environment]::UserInteractive -and -not (Confirm-Yes 'Ready to install memo?' $false)) {
    Write-Info 'Cancelled — nothing was changed.'
    exit 0
}
Write-Host ''

# ── architecture check ────────────────────────────────────────────────────────
# memo ships an x86_64 build, which runs on any 64-bit Windows (native x64, and
# ARM64 via emulation). A previous version rejected genuine 64-bit machines with
# a brittle single check, so detect 64-bit from SEVERAL independent signals and
# only bail when EVERY one says 32-bit — a single misbehaving API can never wrongly
# block a valid machine:
#   - Is64BitOperatingSystem: the canonical .NET check (handles WOW64).
#   - PROCESSOR_ARCHITECTURE: AMD64 / ARM64 / IA64 => 64-bit OS.
#   - PROCESSOR_ARCHITEW6432: only ever set when a 32-bit process runs on a 64-bit
#     OS, so its mere presence proves the OS is 64-bit (covers a 32-bit PowerShell
#     host, where PROCESSOR_ARCHITECTURE would misleadingly read 'x86').
$is64Bit = $false
try { if ([Environment]::Is64BitOperatingSystem) { $is64Bit = $true } } catch { }
if (@('AMD64', 'ARM64', 'IA64') -contains $env:PROCESSOR_ARCHITECTURE) { $is64Bit = $true }
if ($env:PROCESSOR_ARCHITEW6432) { $is64Bit = $true }
if (-not $is64Bit) {
    Write-Fatal 'memo requires 64-bit Windows (this system looks 32-bit). If this is a 64-bit machine, please report it.'
}

# ── resolve latest release version ────────────────────────────────────────────
# `releases/latest` only ever returns a stable release (GitHub excludes
# pre-releases), so fall back to the newest release of any kind when there is
# no stable one yet. Set $env:MEMO_INSTALL_PRE = '1' to prefer the newest
# pre-release outright (the equivalent of install.sh --pre).
Write-Info 'Checking for latest release...'
$Version = $null
if ($env:MEMO_INSTALL_PRE -ne '1') {
    try {
        $latest  = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
        $Version = $latest.tag_name
    } catch { }
}
if (-not $Version) {
    try {
        $releases = @(Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases?per_page=1" -UseBasicParsing)
        if ($releases.Count -gt 0) {
            $Version = $releases[0].tag_name
            if ($releases[0].prerelease) { Write-Warn "No stable release yet — installing pre-release $Version." }
        }
    } catch {
        Write-Fatal "Could not fetch the latest release from GitHub: $_"
    }
}
if (-not $Version) { Write-Fatal 'Could not determine the latest release version.' }

$ZipName  = "memo-$Version-$Target.zip"
$SumsName = "memo-$Version-SHA256SUMS.txt"
$DlUrl    = "$GhBase/releases/download/$Version/$ZipName"
$SumsUrl  = "$GhBase/releases/download/$Version/$SumsName"

# ── download ──────────────────────────────────────────────────────────────────
Write-Info "Downloading memo $Version..."
$TmpDir = Join-Path $env:TEMP "memo-install-$(Get-Random)"
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    Invoke-WebRequest -Uri $DlUrl -OutFile "$TmpDir\$ZipName" -UseBasicParsing
} catch {
    Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    Write-Fatal "Download failed ($DlUrl): $_"
}

# ── verify checksum ───────────────────────────────────────────────────────────
try {
    Invoke-WebRequest -Uri $SumsUrl -OutFile "$TmpDir\$SumsName" -UseBasicParsing
    $sumsContent = Get-Content "$TmpDir\$SumsName"
    $expectedLine = $sumsContent | Where-Object { $_ -match [regex]::Escape($ZipName) }
    if ($expectedLine) {
        $Expected = ($expectedLine -split '\s+')[0].ToLower()
        $Actual   = (Get-FileHash "$TmpDir\$ZipName" -Algorithm SHA256).Hash.ToLower()
        if ($Actual -ne $Expected) {
            Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
            Write-Fatal "Checksum mismatch for $ZipName (expected $Expected, got $Actual). Aborting."
        }
        Write-Ok 'Checksum verified.'
    }
} catch {
    Write-Warn 'Could not fetch SHA256SUMS — skipping checksum verification.'
}

# ── install ───────────────────────────────────────────────────────────────────
Expand-Archive -Path "$TmpDir\$ZipName" -DestinationPath $TmpDir -Force
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item "$TmpDir\memo.exe" "$InstallDir\memo.exe" -Force
Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue

Write-Ok "memo $Version installed to $InstallDir\memo.exe"

# ── add to user PATH ──────────────────────────────────────────────────────────
$UserPath = [System.Environment]::GetEnvironmentVariable('PATH', 'User')
if ($UserPath -notlike "*$InstallDir*") {
    [System.Environment]::SetEnvironmentVariable('PATH', "$InstallDir;$UserPath", 'User')
    $env:PATH = "$InstallDir;$env:PATH"
    Write-Info "Added $InstallDir to your PATH."
    Write-Info 'Open a new terminal window for the change to take effect.'
}

# ── set up the local AI backend (Ollama) ──────────────────────────────────────
# Mirrors install.sh's backend setup: detect the runner, offer to install it,
# write a default config (never clobbering an existing one), and optionally
# pre-download the default model in the background. mlx-lm is Apple Silicon only,
# so Ollama is the backend on Windows.
function Setup-Ollama {
    Write-Host ''
    Write-Info 'Setting up Ollama for AI refinement...'

    $ollamaCmd  = Get-Command ollama -ErrorAction SilentlyContinue
    $haveOllama = [bool]$ollamaCmd

    if ($haveOllama) {
        Write-Ok "Ollama already installed at $($ollamaCmd.Source)"
    } else {
        Write-Warn 'Ollama is not installed.'
        $winget = Get-Command winget -ErrorAction SilentlyContinue
        if ($winget -and (Confirm-Yes 'Install Ollama now with winget?' $false)) {
            try {
                winget install --id Ollama.Ollama -e `
                    --accept-package-agreements --accept-source-agreements
                $ollamaCmd = Get-Command ollama -ErrorAction SilentlyContinue
                if ($ollamaCmd) {
                    Write-Ok 'Ollama installed.'
                    $haveOllama = $true
                } else {
                    Write-Warn 'Ollama installed — open a new terminal so it is on your PATH.'
                }
            } catch {
                Write-Warn 'Ollama install failed. Install it from:  https://ollama.com/download'
            }
        } else {
            Write-Info 'Install Ollama from:  https://ollama.com/download'
        }
    }
    Write-Info "Then pull a model:  ollama pull $OllamaDefaultModel"

    # Point memo at Ollama by writing a config — but never clobber an existing one.
    # memo reads ~/.config/memo/config.toml on every platform (home directory,
    # not %APPDATA%).
    $ConfigDir  = "$env:USERPROFILE\.config\memo"
    $ConfigFile = "$ConfigDir\config.toml"
    if (Test-Path $ConfigFile) {
        Write-Info "Existing config left untouched:  $ConfigFile"
    } else {
        New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
        @"
# memo configuration — using Ollama as the local AI backend.
# Install Ollama from https://ollama.com, then:  ollama pull $OllamaDefaultModel
# memo starts and stops the Ollama server for you on launch.
provider = "ollama"
base_url = "http://localhost:11434/v1"
model    = "$OllamaDefaultModel"
auto_start_server = true
"@ | Set-Content $ConfigFile -Encoding UTF8
        Write-Ok "Configured memo to use Ollama  ($ConfigFile)"
    }

    # Offer to pre-download the default model in the background (needs the ollama
    # binary present). Defaults to No; skipped in non-interactive runs so we never
    # start a multi-GB pull unprompted — matching install.sh.
    if ($haveOllama -and [Environment]::UserInteractive) {
        if (Confirm-Yes "Download the default model ($OllamaDefaultModel, ~400 MB) now in the background?" $false) {
            try {
                Start-Process -FilePath $ollamaCmd.Source `
                    -ArgumentList @('pull', $OllamaDefaultModel) -WindowStyle Hidden | Out-Null
                Write-Ok "Downloading $OllamaDefaultModel in the background — install continues."
            } catch {
                Write-Warn "Couldn't start the download. Pull it later with:  ollama pull $OllamaDefaultModel"
            }
        } else {
            Write-Info "Skipped. Pull it later with:  ollama pull $OllamaDefaultModel"
        }
    }
}

Setup-Ollama

# ── done ──────────────────────────────────────────────────────────────────────
Show-Summary $Version
Write-Ok "Open a new terminal and type 'memo' to launch."
