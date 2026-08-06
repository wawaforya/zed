[CmdletBinding()]
Param(
    [Parameter()][Alias('i')][switch]$Install,
    [Parameter()][Alias('h')][switch]$Help,
    [Parameter()][switch]$SkipRemoteServer,
    [Parameter()][Alias('a')][ValidateSet('x86_64', 'aarch64')][string]$Architecture
)

$ErrorActionPreference = 'Stop'

if ($Help) {
    Write-Output "Usage: bundle-windows-custom.ps1 [-Architecture <x86_64|aarch64>] [-SkipRemoteServer] [-Install]"
    Write-Output "Build a stable Windows installer with the Preview application icon."
    Write-Output "Unless -SkipRemoteServer is set, also build the remote server and install it in ~/.zed_server for native builds."
    exit 0
}

# $releaseChannelPath = Join-Path $PSScriptRoot "..\crates\zed\RELEASE_CHANNEL"
# $releaseChannel = (Get-Content $releaseChannelPath -Raw).Trim()
# if ($releaseChannel -ne 'stable') {
#     throw "Custom Windows bundles must use the stable release channel; found '$releaseChannel'."
# }

$bundleArguments = @{
    IconChannel = 'preview'
}
if ($Architecture) {
    $bundleArguments.Architecture = $Architecture
}
if ($Install) {
    $bundleArguments.Install = $true
}
if ($SkipRemoteServer) {
    $bundleArguments.SkipRemoteServer = $true
}

$workspace = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $workspace
try {
    & "$PSScriptRoot\bundle-windows.ps1" @bundleArguments
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    if (-not $SkipRemoteServer) {
        $hostArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
            'X64' { 'x86_64' }
            'Arm64' { 'aarch64' }
        }
        if ($Architecture -and $Architecture -ne $hostArchitecture) {
            Write-Warning "Built the $Architecture remote server; not installing it on this $hostArchitecture host."
            return
        }

        $channel = $env:ZED_RELEASE_CHANNEL
        $version = 'build'
        if ($channel -ne 'dev') {
            # SSH uses the client's full semver, including build metadata omitted by `remote-server version`.
            $specs = & ".\inno\$hostArchitecture\Zed.exe" --system-specs | Out-String
            if ($LASTEXITCODE -ne 0 -or $specs -notmatch '(?m)^Zed: v([\w.+-]+) ') {
                throw 'Could not determine the bundled Zed client version.'
            }
            $version = $Matches[1]
        }
        $serverDirectory = New-Item -ItemType Directory -Path (Join-Path $env:USERPROFILE '.zed_server') -Force
        $destination = Join-Path $serverDirectory.FullName "zed-remote-server-$channel-$version.exe"
        Copy-Item -LiteralPath ".\target\$hostArchitecture-pc-windows-msvc\release\remote-server.exe" -Destination $destination -Force
        Write-Output "Installed remote server: $destination"
    }
}
finally {
    Pop-Location
}
