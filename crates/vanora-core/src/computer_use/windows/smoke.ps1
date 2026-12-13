[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$VanoraPath,
    [switch]$NativePicker,
    [switch]$NativePickerDisplayControl,
    [switch]$VerifySessionLock,
    [switch]$VerifyClipboard,
    [switch]$VerifyMixedDpi,
    [ValidateNotNullOrEmpty()]
    [string]$VerifyProvider,
    [ValidateNotNullOrEmpty()]
    [string]$VerifyInput
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'Run this smoke test on Windows.'
}
if (-not [Environment]::UserInteractive -or [Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw 'Run this smoke test from an unlocked, dedicated Windows test desktop.'
}

$binary = Get-Item -LiteralPath $VanoraPath
if ($binary.PSIsContainer -or $binary.Name -ne 'vanora.exe') {
    throw 'Pass the path of an unpacked vanora.exe.'
}

$providerEvidence = $null
$inputEvidence = $null
if ($PSBoundParameters.ContainsKey('VerifyProvider') -or $PSBoundParameters.ContainsKey('VerifyInput')) {
    $providerPython = Get-Command -Name python, python3 -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if (-not $providerPython) {
        throw 'Install Python 3 to run the packaged desktop provider smoke test.'
    }
}
if ($PSBoundParameters.ContainsKey('VerifyProvider')) {
    $providerEvidence = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($VerifyProvider)
}
if ($PSBoundParameters.ContainsKey('VerifyInput')) {
    $inputEvidence = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($VerifyInput)
}

function Invoke-DesktopSmoke {
    param(
        [string]$Package,
        [string]$Filter,
        [int]$ExpectedTests,
        [switch]$Exact
    )

    $harnessArgs = @('--ignored', '--test-threads=1', '--nocapture')
    if ($Exact) {
        $harnessArgs += '--exact'
    }
    $output = @()
    & cargo test --locked -p $Package --lib $Filter -- @harnessArgs | Tee-Object -Variable output
    if ($LASTEXITCODE -ne 0) {
        throw "Desktop smoke test failed for $Filter."
    }
    if ($ExpectedTests -eq 1) {
        $testCount = '^running 1 test$'
    } else {
        $testCount = "^running $ExpectedTests tests$"
    }
    if (-not ($output -match $testCount)) {
        throw "Expected $ExpectedTests desktop smoke tests for $Filter."
    }
}

function Set-SmokeEnvironment {
    param([hashtable]$Values)

    foreach ($name in $Values.Keys) {
        if ($null -eq $Values[$name]) {
            Remove-Item -LiteralPath "Env:\$name" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($name, $Values[$name], 'Process')
        }
    }
}

function Invoke-SmokeFixture {
    param([string]$Source, [scriptblock]$Test)

    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $encodedFixture = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($Source))
    $startInfo.Arguments = "-NoProfile -NonInteractive -STA -EncodedCommand $encodedFixture"
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardError = $true
    $fixture = [Diagnostics.Process]::Start($startInfo)
    try {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while ($true) {
            $fixture.Refresh()
            if ($fixture.HasExited) {
                throw "The Windows desktop fixture exited early. $($fixture.StandardError.ReadToEnd())"
            }
            $focusEvents = $env:VANORA_DESKTOP_SMOKE_PASTE_EVENTS
            if (-not $focusEvents) {
                $focusEvents = $env:VANORA_DESKTOP_SMOKE_KEY_EVENTS
            }
            $focusReady = -not $focusEvents -or [System.IO.FileInfo]::new($focusEvents).Length -gt 0
            if ($fixture.MainWindowTitle -ceq $env:VANORA_DESKTOP_SMOKE_WINDOW -and $focusReady) {
                break
            }
            if ($timer.Elapsed.TotalSeconds -ge 15) {
                throw 'The Windows desktop fixture did not become ready.'
            }
            Start-Sleep -Milliseconds 100
        }
        & $Test
    } finally {
        if (-not $fixture.HasExited) {
            [void]$fixture.CloseMainWindow()
            if (-not $fixture.WaitForExit(1000)) {
                Stop-Process -InputObject $fixture -ErrorAction SilentlyContinue
                if (-not $fixture.WaitForExit(3000)) {
                    throw 'The Windows desktop fixture did not stop.'
                }
            }
        }
        $fixture.Dispose()
    }
}

$fixtureScript = @'
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$form = [System.Windows.Forms.Form]::new()
try {
    $form.Text = $env:VANORA_DESKTOP_SMOKE_WINDOW
    $form.StartPosition = 'CenterScreen'
    $form.ClientSize = [System.Drawing.Size]::new(360, 180)
    $form.BackColor = [System.Drawing.Color]::FromArgb(0x24, 0x90, 0xa8)
    if ($env:VANORA_DESKTOP_SMOKE_PASTE_EVENTS) {
        $editor = [System.Windows.Forms.TextBox]::new()
        $editor.Bounds = [System.Drawing.Rectangle]::new(45, 64, 265, 41)
        # Encode the fixture text as ASCII to keep it exact in Windows PowerShell 5.1.
        $editor.Tag = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('VmFub3JhIOeymOi0tCDwn5Gp4oCN8J+agA=='))
        $editor.Add_TextChanged({
            param($sender, $eventArgs)
            if ([string]::Equals($sender.Text, $sender.Tag, [StringComparison]::Ordinal)) {
                [System.IO.File]::AppendAllText($env:VANORA_DESKTOP_SMOKE_PASTE_EVENTS, "paste-text`n")
            }
        })
        $form.Controls.Add($editor)
        $form.ActiveControl = $editor
    } else {
        if ($env:VANORA_DESKTOP_SMOKE_POINTER_EVENTS) {
            $form.Add_MouseMove({
                param($sender, $eventArgs)
                $bounds = [System.Windows.Forms.Screen]::FromControl($sender).Bounds
                $cursor = $sender.PointToScreen($eventArgs.Location)
                $position = @($bounds.X, $bounds.Y, $bounds.Width, $bounds.Height, $cursor.X, $cursor.Y)
                $record = ConvertTo-Json -InputObject $position -Compress
                [System.IO.File]::AppendAllText($env:VANORA_DESKTOP_SMOKE_POINTER_EVENTS, $record + "`n")
            })
        }

        $button = [System.Windows.Forms.Button]::new()
        $button.Text = $env:VANORA_DESKTOP_SMOKE_INITIAL_LABEL
        $button.Bounds = [System.Drawing.Rectangle]::new(45, 64, 265, 41)
        $button.FlatStyle = 'System'
        $button.Tag = 0
        $button.Add_Click({
            param($sender, $eventArgs)
            $sender.Tag = [int]$sender.Tag + 1
            $sender.Text = '{0} {1}' -f $env:VANORA_DESKTOP_SMOKE_INITIAL_LABEL, $sender.Tag
        })
        $form.Controls.Add($button)
        $form.ActiveControl = $button
        if ($env:VANORA_DESKTOP_SMOKE_KEY_EVENTS) {
            $form.KeyPreview = $true
            $form.Add_KeyDown({
                param($sender, $eventArgs)
                if ([string]$eventArgs.KeyCode -ceq 'F2') {
                    [System.IO.File]::AppendAllText($env:VANORA_DESKTOP_SMOKE_KEY_EVENTS, "f2-down`n")
                    $eventArgs.Handled = $true
                }
            })
            $form.Add_KeyUp({
                param($sender, $eventArgs)
                if ([string]$eventArgs.KeyCode -ceq 'F2') {
                    [System.IO.File]::AppendAllText($env:VANORA_DESKTOP_SMOKE_KEY_EVENTS, "f2-up`n")
                    $eventArgs.Handled = $true
                }
            })
        }
    }
    $form.Add_Shown({
        param($sender, $eventArgs)
        $sender.Activate()
        $focusEvents = $env:VANORA_DESKTOP_SMOKE_PASTE_EVENTS
        $ready = 'paste-ready'
        if (-not $focusEvents) {
            $focusEvents = $env:VANORA_DESKTOP_SMOKE_KEY_EVENTS
            $ready = 'keys-ready'
        }
        if ($focusEvents -and $sender.ActiveControl.Focus()) {
            [System.IO.File]::AppendAllText($focusEvents, $ready + "`n")
        }
    })
    [void]$form.ShowDialog()
} finally {
    $form.Dispose()
}
'@

$smokeEnvironment = @{
    VANORA_DESKTOP_SMOKE_BINARY = $binary.FullName
    VANORA_DESKTOP_SMOKE_WINDOW = "Vanora installed desktop fixture $([Guid]::NewGuid())"
    VANORA_DESKTOP_SMOKE_INITIAL_LABEL = 'Vanora press fixture'
    VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL = 'Vanora press fixture 1'
    VANORA_DESKTOP_SMOKE_POINTER_EVENTS = $null
    VANORA_DESKTOP_SMOKE_KEY_EVENTS = $null
    VANORA_DESKTOP_SMOKE_PASTE_EVENTS = $null
    VANORA_DESKTOP_SMOKE_X11_DISPLAY = $null
}
$previousEnvironment = @{}
foreach ($name in $smokeEnvironment.Keys) {
    $previousEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}

$repository = Join-Path $PSScriptRoot '..\..\..\..\..'
$providerScript = Join-Path $repository 'crates\vanora-core\src\runtime\computer_use_transport\fixtures\installed_provider_smoke.py'
Push-Location -LiteralPath $repository
try {
    & cargo test --locked -p vanora-core --lib --no-run
    if ($LASTEXITCODE -ne 0) {
        throw 'Could not build the installed desktop smoke tests.'
    }

    if ($NativePickerDisplayControl) {
        $smokeEnvironment.VANORA_DESKTOP_SMOKE_POINTER_EVENTS = [System.IO.Path]::GetTempFileName()
    }
    $smokeEnvironment.VANORA_DESKTOP_SMOKE_KEY_EVENTS = [System.IO.Path]::GetTempFileName()
    Set-SmokeEnvironment $smokeEnvironment

    Invoke-SmokeFixture -Source $fixtureScript -Test {
        if ($providerEvidence) {
            $providerArgs = @(
                $providerScript
                '--ephemeral'
                '--vanora', $binary.FullName
                '--window', $env:VANORA_DESKTOP_SMOKE_WINDOW
                '--evidence-dir', $providerEvidence
            )
            & $providerPython.Source @providerArgs
            if ($LASTEXITCODE -ne 0) {
                throw 'Packaged desktop provider smoke test failed.'
            }
        }
        Invoke-DesktopSmoke -Package vanora-core -Filter 'installed_desktop_helper_' -ExpectedTests 2
        Invoke-DesktopSmoke -Package vanora-core -Filter 'runtime::computer_use_transport::installed_tests::windows_takeover_smoke::installed_windows_takeover_releases_the_native_key' -ExpectedTests 1 -Exact
        if ($NativePicker) {
            Invoke-DesktopSmoke -Package vanora-core -Filter 'runtime::computer_use_transport::installed_tests::installed_windows_native_picker_scopes_the_selected_window' -ExpectedTests 1 -Exact
        }
        if ($NativePickerDisplayControl) {
            Invoke-DesktopSmoke -Package vanora-core -Filter 'runtime::computer_use_transport::installed_tests::installed_windows_native_picker_scopes_display_control' -ExpectedTests 1 -Exact
        }
    }

    if ($inputEvidence) {
        & $providerPython.Source $providerScript --ephemeral --verify-input --vanora $binary.FullName --evidence-dir $inputEvidence
        if ($LASTEXITCODE -ne 0) {
            throw 'Packaged desktop input smoke test failed.'
        }
    }

    if ($VerifyClipboard) {
        Write-Warning 'Testing clipboard paste replaces the current clipboard with fixture text.'
        $smokeEnvironment.VANORA_DESKTOP_SMOKE_WINDOW = "Vanora installed clipboard fixture $([Guid]::NewGuid())"
        $smokeEnvironment.VANORA_DESKTOP_SMOKE_PASTE_EVENTS = [System.IO.Path]::GetTempFileName()
        Set-SmokeEnvironment $smokeEnvironment
        Invoke-SmokeFixture -Source $fixtureScript -Test {
            Invoke-DesktopSmoke -Package vanora-core -Filter 'runtime::computer_use_transport::installed_tests::installed_clipboard_paste_reaches_the_native_editor' -ExpectedTests 1 -Exact
        }
        Invoke-DesktopSmoke -Package vanora-core -Filter 'computer_use::windows::native_tests::pastes_unicode_into_a_native_window' -ExpectedTests 1 -Exact
    }
    $coordinateCase = 'maps_scaled_and_cropped_frames_to_real_windows_pointer_input'
    if ($VerifyMixedDpi) {
        $coordinateCase = 'maps_frames_after_moving_between_windows_dpi_scales'
    }
    foreach ($case in @(
        'captures_and_types_into_a_native_window',
        'scoped_window_survives_minimizing_and_revokes_when_destroyed',
        $coordinateCase,
        'reads_only_visible_labels_from_the_authorized_window',
        'invokes_a_native_button_once_from_its_scoped_snapshot'
    )) {
        Invoke-DesktopSmoke -Package vanora-core -Filter "computer_use::windows::native_tests::$case" -ExpectedTests 1 -Exact
    }
    Invoke-DesktopSmoke -Package vanora-core -Filter 'computer_use::windows::session_watch::tests::queued_lock_and_unlock_revoke_an_existing_grant' -ExpectedTests 1 -Exact
    if ($VerifySessionLock) {
        Invoke-DesktopSmoke -Package vanora-core -Filter 'computer_use::windows::session_watch::tests::real_lock_and_unlock_revoke_an_existing_grant' -ExpectedTests 1 -Exact
    }
} finally {
    Set-SmokeEnvironment $previousEnvironment
    if ($smokeEnvironment.VANORA_DESKTOP_SMOKE_POINTER_EVENTS) {
        Remove-Item -LiteralPath $smokeEnvironment.VANORA_DESKTOP_SMOKE_POINTER_EVENTS
    }
    if ($smokeEnvironment.VANORA_DESKTOP_SMOKE_KEY_EVENTS) {
        Remove-Item -LiteralPath $smokeEnvironment.VANORA_DESKTOP_SMOKE_KEY_EVENTS
    }
    if ($smokeEnvironment.VANORA_DESKTOP_SMOKE_PASTE_EVENTS) {
        Remove-Item -LiteralPath $smokeEnvironment.VANORA_DESKTOP_SMOKE_PASTE_EVENTS
    }
    Pop-Location
}
