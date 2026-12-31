<#
.SYNOPSIS
Repeatable Windows smoke test for the Mappamente console and desktop binaries.

.DESCRIPTION
1. Converts a generated OPML file through .mappa, FreeMind and back with the
   console binary and checks notes/links survived.
2. Launches the real desktop GUI with the OPML file, waits for its window,
   presses Ctrl+Shift+A to open the AI panel and captures screenshots.
3. Verifies the window rendered non-uniform pixels and closes cleanly through
   WM_CLOSE.

Requires an interactive Windows desktop session and binaries built beforehand
(for example `cargo build`). Screenshots are written to target/gui-smoke.

.PARAMETER Exe
Path to mappamente-desktop.exe. Defaults to target/release then target/debug.

.PARAMETER Cli
Path to mappamente.exe. Defaults to target/release then target/debug.

.PARAMETER ArtifactsDir
Directory for screenshots. Defaults to target/gui-smoke.

.PARAMETER KeepOpen
Leave the GUI running after screenshots for manual inspection.
#>
param(
    [string]$Exe = "",
    [string]$Cli = "",
    [string]$ArtifactsDir = "",
    [switch]$KeepOpen
)

$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
function Resolve-Binary([string]$explicit, [string]$name) {
    if ($explicit) {
        if (-not (Test-Path -LiteralPath $explicit)) {
            throw "Binary not found: $explicit"
        }
        return (Resolve-Path -LiteralPath $explicit).Path
    }
    foreach ($profile in @('release', 'debug')) {
        $candidate = Join-Path $repo "target\$profile\$name"
        if (Test-Path -LiteralPath $candidate) {
            return $candidate
        }
    }
    throw "Cannot find $name under target\release or target\debug. Run 'cargo build' first."
}

$Exe = Resolve-Binary $Exe 'mappamente-desktop.exe'
$Cli = Resolve-Binary $Cli 'mappamente.exe'
if (-not $ArtifactsDir) {
    $ArtifactsDir = Join-Path $repo 'target\gui-smoke'
}
New-Item -ItemType Directory -Force -Path $ArtifactsDir | Out-Null

$work = Join-Path $env:TEMP ("mappamente-gui-smoke-{0}-{1}" -f $PID, (Get-Random))
New-Item -ItemType Directory -Force -Path $work | Out-Null

try {
    # 1. Real CLI conversion round trip.
    $source = Join-Path $work 'smoke.opml'
    $opml = @'
<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
  <head><title>GUI smoke</title></head>
  <body>
    <outline text="Central idea" _note="Root note">
      <outline text="First branch" _note="Line one&#10;Line two" _link="https://example.com/docs">
        <outline text="Detail A"/>
        <outline text="Detail B"/>
      </outline>
      <outline text="Second branch">
        <outline text="Detail C"/>
      </outline>
    </outline>
  </body>
</opml>
'@
    Set-Content -LiteralPath $source -Value $opml -Encoding UTF8
    $mappa = Join-Path $work 'smoke.mappa'
    $mm = Join-Path $work 'smoke.mm'
    $back = Join-Path $work 'back.mappa'

    foreach ($arguments in @(
        @('convert', $source, $mappa),
        @('convert', $mappa, $mm),
        @('convert', $mm, $back)
    )) {
        & $Cli @arguments | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "CLI conversion failed: $Cli $($arguments -join ' ')"
        }
    }
    $backText = Get-Content -Raw -LiteralPath $back
    if ($backText -notmatch 'https://example\.com/docs' -or $backText -notmatch 'Line one\\nLine two') {
        throw 'OPML/FreeMind round trip lost node link or note'
    }
    $mmText = Get-Content -Raw -LiteralPath $mm
    if ($mmText -notmatch '<richcontent TYPE="NOTE">' -or $mmText -notmatch 'LINK="https://example.com/docs"') {
        throw 'FreeMind export missing note or link'
    }
    Write-Host "CLI smoke OK: $back"

    # 2. Real desktop GUI launch, screenshot and clean close.
    Add-Type -AssemblyName System.Drawing
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class SmokeWin32 {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    public static void Chord(byte modifier1, byte modifier2, byte key) {
        keybd_event(modifier1, 0, 0, UIntPtr.Zero);
        keybd_event(modifier2, 0, 0, UIntPtr.Zero);
        keybd_event(key, 0, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        keybd_event(key, 0, 2, UIntPtr.Zero);
        keybd_event(modifier2, 0, 2, UIntPtr.Zero);
        keybd_event(modifier1, 0, 2, UIntPtr.Zero);
    }
}
'@
    try {
        [void][SmokeWin32]::SetProcessDpiAwarenessContext([IntPtr](-4))
    } catch {
        # Older Windows versions lack this API; the default DPI mode still works.
    }

    $process = Start-Process -FilePath $Exe -ArgumentList "`"$source`"" -PassThru
    try {
        $deadline = (Get-Date).AddSeconds(20)
        $handle = [IntPtr]::Zero
        while ((Get-Date) -lt $deadline) {
            $process.Refresh()
            if ($process.HasExited) {
                throw "GUI exited early with code $($process.ExitCode)"
            }
            if ($process.MainWindowHandle -ne [IntPtr]::Zero -and $process.MainWindowTitle -like '*smoke.opml*') {
                $handle = $process.MainWindowHandle
                break
            }
            Start-Sleep -Milliseconds 150
        }
        if ($handle -eq [IntPtr]::Zero) {
            throw "GUI window did not appear (title: '$($process.MainWindowTitle)')"
        }
        Write-Host "GUI window OK: $($process.MainWindowTitle)"

        [void][SmokeWin32]::SetForegroundWindow($handle)
        Start-Sleep -Milliseconds 800

        function Save-WindowShot([string]$name) {
            $rect = New-Object SmokeWin32+RECT
            [void][SmokeWin32]::GetWindowRect($handle, [ref]$rect)
            $width = $rect.Right - $rect.Left
            $height = $rect.Bottom - $rect.Top
            if ($width -lt 200 -or $height -lt 150) {
                throw "Unexpected GUI window size ${width}x${height}"
            }
            $bitmap = New-Object System.Drawing.Bitmap($width, $height)
            $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
            try {
                $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
                $path = Join-Path $ArtifactsDir $name
                $bitmap.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
                return [pscustomobject]@{ Path = $path; Bitmap = $bitmap; Width = $width; Height = $height }
            } finally {
                $graphics.Dispose()
            }
        }

        $shot = Save-WindowShot 'gui-smoke.png'
        try {
            $colors = New-Object 'System.Collections.Generic.HashSet[int]'
            for ($y = 10; $y -lt $shot.Height; $y += 40) {
                for ($x = 10; $x -lt $shot.Width; $x += 40) {
                    [void]$colors.Add($shot.Bitmap.GetPixel($x, $y).ToArgb())
                }
            }
            if ($colors.Count -lt 3) {
                throw "Screenshot looks blank (only $($colors.Count) sampled colors)"
            }
        } finally {
            $shot.Bitmap.Dispose()
        }
        Write-Host "Screenshot saved: $($shot.Path)"

        # Open the AI side panel through its keyboard shortcut and capture it.
        [void][SmokeWin32]::SetForegroundWindow($handle)
        Start-Sleep -Milliseconds 250
        [SmokeWin32]::Chord(0x11, 0x10, 0x41)
        Start-Sleep -Milliseconds 800
        $aiShot = Save-WindowShot 'gui-smoke-ai-panel.png'
        $aiShot.Bitmap.Dispose()
        Write-Host "AI panel screenshot saved: $($aiShot.Path)"

        if (-not $KeepOpen) {
            [void][SmokeWin32]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
            if (-not $process.WaitForExit(8000)) {
                throw 'GUI did not close gracefully after WM_CLOSE'
            }
            Write-Host 'GUI closed cleanly.'
        }
    } finally {
        if (-not $KeepOpen -and -not $process.HasExited) {
            $process.Kill()
        }
    }
    Write-Host "Smoke test passed. Artifacts: $ArtifactsDir"
} finally {
    if (-not $KeepOpen) {
        Remove-Item -Recurse -Force -LiteralPath $work -ErrorAction SilentlyContinue
    }
}
