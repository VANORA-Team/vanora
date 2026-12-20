[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$VanoraPath,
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
if (-not ($PSBoundParameters.ContainsKey('VerifyProvider') -or $PSBoundParameters.ContainsKey('VerifyInput'))) {
    throw 'Pass -VerifyProvider, -VerifyInput, or both.'
}
$providerPython = Get-Command -Name python, python3 -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1
if (-not $providerPython) {
    throw 'Install Python 3 to run the packaged desktop provider smoke test.'
}
if ($PSBoundParameters.ContainsKey('VerifyProvider')) {
    $providerEvidence = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($VerifyProvider)
}
if ($PSBoundParameters.ContainsKey('VerifyInput')) {
    $inputEvidence = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($VerifyInput)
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
            if ($fixture.MainWindowTitle -ceq $env:VANORA_DESKTOP_SMOKE_WINDOW) {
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
    $form.Add_Shown({
        param($sender, $eventArgs)
        $sender.Activate()
    })
    [void]$form.ShowDialog()
} finally {
    $form.Dispose()
}
'@

$smokeEnvironment = @{
    VANORA_DESKTOP_SMOKE_WINDOW = "Vanora installed desktop fixture $([Guid]::NewGuid())"
    VANORA_DESKTOP_SMOKE_INITIAL_LABEL = 'Vanora press fixture'
}
$previousEnvironment = @{}
foreach ($name in $smokeEnvironment.Keys) {
    $previousEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}

$repository = Join-Path $PSScriptRoot '..\..\..\..\..'
$providerScript = Join-Path $repository 'crates\vanora-core\src\runtime\computer_use_transport\fixtures\installed_provider_smoke.py'
Push-Location -LiteralPath $repository
try {
    Set-SmokeEnvironment $smokeEnvironment

    if ($providerEvidence) {
        Invoke-SmokeFixture -Source $fixtureScript -Test {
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
    }

    if ($inputEvidence) {
        & $providerPython.Source $providerScript --ephemeral --verify-input --vanora $binary.FullName --evidence-dir $inputEvidence
        if ($LASTEXITCODE -ne 0) {
            throw 'Packaged desktop input smoke test failed.'
        }
    }
} finally {
    Set-SmokeEnvironment $previousEnvironment
    Pop-Location
}
