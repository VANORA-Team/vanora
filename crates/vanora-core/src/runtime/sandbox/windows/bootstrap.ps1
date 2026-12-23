# PowerShell cannot read execution policy in MXC. For bare commands use
# the companion launcher from the same package, including newly added CLIs.
$ExecutionContext.InvokeCommand.PostCommandLookupAction = {
    param($name, $lookup)
    if ($lookup.Command -is [Management.Automation.ExternalScriptInfo] -and
        $name -notmatch '[\\/]|\.ps1$') {
        $cmd = [IO.Path]::ChangeExtension($lookup.Command.Path, '.cmd')
        if ([IO.File]::Exists($cmd)) {
            $lookup.Command = $ExecutionContext.InvokeCommand.GetCommand(
                $cmd, [Management.Automation.CommandTypes]::Application)
        }
    }
}

# Node's JS realpath walks every parent up to the volume root. MXC only
# grants the workspace and the installation, so preserve both entry points.
$env:NODE_OPTIONS = '--preserve-symlinks --preserve-symlinks-main'
$env:GitRepositoryConfigurationScope = 'local'
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE = '1'
$env:DOTNET_NOLOGO = '1'
$env:DOTNET_ADD_GLOBAL_TOOLS_TO_PATH = '0'

if (Get-Command python.exe -CommandType Application -ErrorAction Ignore) {
    if (!(Get-Command python3.exe -CommandType Application -ErrorAction Ignore)) {
        Set-Alias python3 python.exe
    }
    function Invoke-VanoraPip { python.exe -m pip @args }
    Set-Alias pip Invoke-VanoraPip
    Set-Alias pip3 Invoke-VanoraPip
}

# On a secondary drive Git for Windows cannot canonicalize the current
# directory. Only bind the exact worktree which the host has already trusted.
# Do not use a batch file for this. cmd.exe would change ^, | and % arguments.
if ($env:GIT_CONFIG_COUNT -eq '1' -and
    $PWD.Path.Replace('\','/') -eq $env:GIT_CONFIG_VALUE_0 -and
    $PWD.Drive.Name -ne [IO.Path]::GetPathRoot($env:SystemRoot).Substring(0,1)) {
    function Invoke-VanoraGit {
        Set-StrictMode -Off
        # PowerShell gives a program its arguments as they are written. A
        # function does not see the first -- and gets %h,%s or -L:name:file in
        # parts. Put them together again from the text of this call.
        $read = 'NonPublic,Instance,GetField,GetProperty'
        $call = $MyInvocation.GetType().InvokeMember('ScriptPosition', $read, $null, $MyInvocation, $null).Text
        $written = @([Management.Automation.Language.Parser]::ParseInput($call, [ref]$null, [ref]$null).Find({
            $args[0] -is [Management.Automation.Language.CommandAst] }, $true).CommandElements | Select-Object -Skip 1)
        if (@($written | Where-Object Splatted).Count -gt 1) { throw 'Pass at most one @list to git.' }
        $splatted = $args.Count
        foreach ($item in $written) {
            if (!$item.Splatted -and $item.ParameterName -ne '-') { $splatted -= 1 + [bool]$item.Argument }
        }
        $list = @(); $next = 0
        foreach ($item in $written) {
            if ($item.ParameterName -eq '-') { $list += '--'; continue }
            $count = if ($item.Splatted) { $splatted } else { 1 + [bool]$item.Argument }
            if (!$count) { continue }
            $value = @($args[$next..($next + $count - 1)]); $next += $count
            if ($item.Argument) {
                if ($item.Argument.Elements) { $value[1] = $value[1] -join ',' }
                if ($item.Extent.Text -notmatch '^\S+:\s') { $value = -join $value }
            } elseif ($item.Elements -and ($item.Elements.Extent.Text -join ',') -ceq $item.Extent.Text) {
                $value = @($value[0] | ForEach-Object { "$_" }) -join ','
            }
            $list += $value
        }
        if (!$written) { $list = $args }
        $bind = @()
        if ($PWD.Path.Replace('\','/') -eq $env:GIT_CONFIG_VALUE_0) {
            $bind = '-C', $env:TEMP, "--git-dir=$PWD\.git", "--work-tree=$PWD"
        }
        if ($MyInvocation.ExpectingInput) { $input | git.exe @bind @list } else { git.exe @bind @list }
        if ($LASTEXITCODE) {
            # Only this makes $? report the failure to the caller of a function.
            $target = $ExecutionContext
            foreach ($name in '_context', 'CurrentCommandProcessor', 'CommandRuntime', 'PipelineProcessor') {
                $target = $target.GetType().InvokeMember($name, $read, $null, $target, $null)
            }
            $null = $target.GetType().InvokeMember('ExecutionFailed', 'NonPublic,Instance,SetProperty', $null, $target, @($true))
        }
    }
    Set-Alias git Invoke-VanoraGit
}

# pnpm canonicalizes its temporary directory and project even for --version.
# Prefer Windows native resolution. In the workspace MXC can also reject
# final-name queries for ordinary files that are accessible by their names.
function Invoke-VanoraPnpm {
    $previous = $env:NODE_OPTIONS
    $compat = Join-Path $env:TEMP 'vanora-pnpm.cjs'
    [IO.File]::WriteAllText($compat, @'
const fs = require('node:fs');
const path = require('node:path');
const sync = fs.realpathSync;
const asyncPath = fs.promises.realpath;
function resolve(file, options, error) {
  if (error.code !== 'EPERM' || typeof file !== 'string') throw error;
  const full = path.resolve(file);
  const local = path.relative(process.cwd(), full);
  if (local.startsWith('..') || path.isAbsolute(local) || fs.lstatSync(full).isSymbolicLink()) throw error;
  return (options?.encoding ?? options) === 'buffer' ? Buffer.from(full) : full;
}
fs.realpathSync = Object.assign(function(file, options) {
  try { return sync.native(file, options); }
  catch (error) { return resolve(file, options, error); }
}, { native: sync.native });
fs.promises.realpath = async function(file, options) {
  try { return await asyncPath(file, options); }
  catch (error) { return resolve(file, options, error); }
};
require('node:module').syncBuiltinESMExports();
'@
    )
    try {
        $env:NODE_OPTIONS += ' --require="' + $compat.Replace('\','/') + '"'
        if (Get-Command pnpm.cmd -CommandType Application -ErrorAction Ignore) {
            pnpm.cmd @args
        } else {
            pnpm.exe @args
        }
    } finally { $env:NODE_OPTIONS = $previous }
}
$env:pnpm_config_node_linker = 'hoisted'
$env:pnpm_config_package_import_method = 'copy'
if (Get-Command pnpm.cmd,pnpm.exe -CommandType Application -ErrorAction Ignore) {
    Set-Alias pnpm Invoke-VanoraPnpm
}

# Windows bsdtar calls GetDiskFreeSpace on the volume root while creating
# archives. CMake ships a compatible libarchive frontend for these forms.
if (Get-Command cmake.exe -CommandType Application -ErrorAction Ignore) {
    function Invoke-VanoraTar {
        if ($args[0] -cmatch '^-?c[zjJ]?f$') { cmake.exe -E tar @args }
        else { tar.exe @args }
    }
    Set-Alias tar Invoke-VanoraTar
}
