[CmdletBinding()]
Param(
    [Parameter()][Alias('a')][ValidateSet('x86_64', 'aarch64')][string]$Architecture,
    [Parameter()][ValidateRange(1, 10)][int]$RetryCount = 3,
    [Parameter()][string]$OutputPath,
    [Parameter()][Alias('i')][switch]$Install,
    [Parameter()][Alias('h')][switch]$Help
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

if ($Help) {
    Write-Output 'Usage: package-windows-custom.ps1 [-Architecture <x86_64|aarch64>] [-RetryCount <1-10>] [-OutputPath <path>] [-Install]'
    Write-Output 'Package an already prepared inno/<architecture> directory without rebuilding Zed.'
    exit 0
}

$osArchitecture = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    'X64' { 'x86_64' }
    'Arm64' { 'aarch64' }
    default { throw 'Unsupported operating system architecture.' }
}

if (-not $Architecture) {
    $Architecture = $osArchitecture
}

$workspace = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$innoDirectory = Join-Path $workspace "inno\$Architecture"
$issFilePath = Join-Path $innoDirectory 'zed.iss'

$requiredPaths = @(
    'Zed.exe',
    'bin\zed.exe',
    'tools\auto_update_helper.exe',
    'appx\zed_explorer_command_injector.appx',
    'appx\zed_explorer_command_injector.dll',
    'conpty.dll',
    'zed.iss',
    'app-icon-preview.ico'
)

if ($Architecture -eq 'x86_64') {
    $requiredPaths += @('amd_ags_x64.dll', 'x64\OpenConsole.exe', 'arm64\OpenConsole.exe')
} else {
    $requiredPaths += 'arm64\OpenConsole.exe'
}

$missingPaths = @(
    $requiredPaths |
        Where-Object { -not (Test-Path -LiteralPath (Join-Path $innoDirectory $_) -PathType Leaf) }
)
if ($missingPaths.Count -ne 0) {
    throw "The prepared package directory is incomplete. Missing: $($missingPaths -join ', '). Run bundle-windows-custom.ps1 through the preparation steps first."
}

$metadata = cargo metadata --no-deps --offline --format-version 1 | ConvertFrom-Json
$zedPackage = $metadata.packages | Where-Object { $_.name -eq 'zed' } | Select-Object -First 1
if (-not $zedPackage) {
    throw 'Could not find the zed package in Cargo metadata.'
}

$version = $zedPackage.version
$zedVersionInfo = (Get-Item -LiteralPath (Join-Path $innoDirectory 'Zed.exe')).VersionInfo
if ($zedVersionInfo.FileVersion -and $zedVersionInfo.FileVersion -ne $version) {
    throw "The staged Zed.exe is version $($zedVersionInfo.FileVersion), but the current workspace is version $version. Refusing to create a mislabeled installer."
}

$channel = (Get-Content -LiteralPath (Join-Path $workspace 'crates\zed\RELEASE_CHANNEL') -Raw).Trim()
if ($zedVersionInfo.ProductVersion -match '\+(stable|preview|nightly|dev)\.' -and $Matches[1] -ne $channel) {
    throw "The staged Zed.exe is for channel $($Matches[1]), but RELEASE_CHANNEL is $channel."
}

$application = switch ($channel) {
    'stable' {
        @{
            AppId = '{{2DB0DA96-CA55-49BB-AF4F-64AF36A86712}'
            AppName = 'Zed'
            AppDisplayName = 'Zed'
            RegValueName = 'Zed'
            AppMutex = 'Zed-Stable-Instance-Mutex'
            AppUserId = 'ZedIndustries.Zed'
            ShellNameShort = 'Z&ed'
            AppxFullName = 'ZedIndustries.Zed_1.0.0.0_neutral__japxn1gcva8rg'
        }
    }
    'preview' {
        @{
            AppId = '{{F70E4811-D0E2-4D88-AC99-D63752799F95}'
            AppName = 'Zed Preview'
            AppDisplayName = 'Zed Preview'
            RegValueName = 'ZedPreview'
            AppMutex = 'Zed-Preview-Instance-Mutex'
            AppUserId = 'ZedIndustries.Zed.Preview'
            ShellNameShort = 'Z&ed Preview'
            AppxFullName = 'ZedIndustries.Zed.Preview_1.0.0.0_neutral__japxn1gcva8rg'
        }
    }
    'nightly' {
        @{
            AppId = '{{1BDB21D3-14E7-433C-843C-9C97382B2FE0}'
            AppName = 'Zed Nightly'
            AppDisplayName = 'Zed Nightly'
            RegValueName = 'ZedNightly'
            AppMutex = 'Zed-Nightly-Instance-Mutex'
            AppUserId = 'ZedIndustries.Zed.Nightly'
            ShellNameShort = 'Z&ed Editor Nightly'
            AppxFullName = 'ZedIndustries.Zed.Nightly_1.0.0.0_neutral__japxn1gcva8rg'
        }
    }
    'dev' {
        @{
            AppId = '{{8357632E-24A4-4F32-BA97-E575B4D1FE5D}'
            AppName = 'Zed Dev'
            AppDisplayName = 'Zed Dev'
            RegValueName = 'ZedDev'
            AppMutex = 'Zed-Dev-Instance-Mutex'
            AppUserId = 'ZedIndustries.Zed.Dev'
            ShellNameShort = 'Z&ed Dev'
            AppxFullName = 'ZedIndustries.Zed.Dev_1.0.0.0_neutral__japxn1gcva8rg'
        }
    }
    default { throw "Cannot package release channel '$channel'." }
}

if (-not $OutputPath) {
    $OutputPath = Join-Path $workspace "target\Zed-$Architecture.exe"
} elseif (-not [System.IO.Path]::IsPathRooted($OutputPath)) {
    $OutputPath = Join-Path $workspace $OutputPath
}
$OutputPath = [System.IO.Path]::GetFullPath($OutputPath)
if ([System.IO.Path]::GetExtension($OutputPath) -ne '.exe') {
    throw 'OutputPath must name an .exe file.'
}

$outputDirectory = Split-Path -Parent $OutputPath
New-Item -Path $outputDirectory -ItemType Directory -Force | Out-Null
$outputBaseName = [System.IO.Path]::GetFileNameWithoutExtension($OutputPath)

$innoSetup = Get-Command 'iscc.exe' -ErrorAction SilentlyContinue
if (-not $innoSetup) {
    $defaultInnoSetupPath = 'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
    if (-not (Test-Path -LiteralPath $defaultInnoSetupPath -PathType Leaf)) {
        throw 'Could not find iscc.exe in PATH or the default Inno Setup 6 installation directory.'
    }
    $innoSetupPath = $defaultInnoSetupPath
} else {
    $innoSetupPath = $innoSetup.Source
}

$previousSignBundle = $env:ZED_SIGN_BUNDLE
$env:ZED_SIGN_BUNDLE = $null
try {
    for ($attempt = 1; $attempt -le $RetryCount; $attempt++) {
        $temporaryOutputDirectory = Join-Path ([System.IO.Path]::GetTempPath()) "zed-inno-$Architecture-$PID-$([guid]::NewGuid().ToString('N'))"
        New-Item -Path $temporaryOutputDirectory -ItemType Directory | Out-Null

        try {
            $definitions = [ordered]@{
                AppId = $application.AppId
                AppIconName = 'app-icon-preview'
                OutputDir = $temporaryOutputDirectory
                AppSetupName = $outputBaseName
                AppName = $application.AppName
                AppDisplayName = $application.AppDisplayName
                RegValueName = $application.RegValueName
                AppMutex = $application.AppMutex
                AppExeName = 'Zed'
                ResourcesDir = $innoDirectory
                ShellNameShort = $application.ShellNameShort
                AppUserId = $application.AppUserId
                Version = $version
                SourceDir = $workspace
                AppxFullName = $application.AppxFullName
            }

            $innoArguments = @($issFilePath)
            foreach ($definition in $definitions.GetEnumerator()) {
                $innoArguments += "/d$($definition.Key)=`"$($definition.Value)`""
            }

            Write-Output "Packaging attempt $attempt of $RetryCount from $innoDirectory"
            $process = Start-Process -FilePath $innoSetupPath -ArgumentList $innoArguments -NoNewWindow -Wait -PassThru
            $temporaryInstaller = Join-Path $temporaryOutputDirectory "$outputBaseName.exe"
            if ($process.ExitCode -eq 0 -and (Test-Path -LiteralPath $temporaryInstaller -PathType Leaf)) {
                Move-Item -LiteralPath $temporaryInstaller -Destination $OutputPath -Force
                Write-Output "Package created: $OutputPath"
                if ($Install) {
                    Start-Process -FilePath $OutputPath
                }
                exit 0
            }

            Write-Warning "Inno Setup failed with exit code $($process.ExitCode)."
        } finally {
            if (Test-Path -LiteralPath $temporaryOutputDirectory) {
                Remove-Item -LiteralPath $temporaryOutputDirectory -Recurse -Force -ErrorAction SilentlyContinue
            }
        }

        if ($attempt -lt $RetryCount) {
            Start-Sleep -Seconds (2 * $attempt)
        }
    }
} finally {
    $env:ZED_SIGN_BUNDLE = $previousSignBundle
}

throw "Inno Setup failed after $RetryCount attempts. Capture the failure with Process Monitor to identify the process opening the temporary installer."
