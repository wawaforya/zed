[CmdletBinding()]
Param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ZedArguments
)

$ErrorActionPreference = 'Stop'

$environmentVariableNames = @(
    'ZED_RELEASE_CHANNEL',
    'RELEASE_CHANNEL',
    'ZED_APP_ICON_CHANNEL'
)
$processEnvironmentTarget = [System.EnvironmentVariableTarget]::Process
$previousEnvironmentVariables = @{}

foreach ($environmentVariableName in $environmentVariableNames) {
    $previousEnvironmentVariables[$environmentVariableName] = [Environment]::GetEnvironmentVariable(
        $environmentVariableName,
        $processEnvironmentTarget
    )
    [Environment]::SetEnvironmentVariable(
        $environmentVariableName,
        'dev',
        $processEnvironmentTarget
    )
}

$workspace = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $workspace
try {
    & cargo run --package zed -- @ZedArguments
    if ($LASTEXITCODE -ne 0) {
        throw "cargo run failed with exit code $LASTEXITCODE."
    }
}
finally {
    Pop-Location
    foreach ($environmentVariableName in $environmentVariableNames) {
        [Environment]::SetEnvironmentVariable(
            $environmentVariableName,
            $previousEnvironmentVariables[$environmentVariableName],
            $processEnvironmentTarget
        )
    }
}
