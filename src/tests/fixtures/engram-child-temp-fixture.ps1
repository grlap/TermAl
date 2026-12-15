$ErrorActionPreference = "Stop"

$projectFile = $null
$engramHome = $null
for ($index = 0; $index -lt $args.Count - 1; $index += 1) {
    if ($args[$index] -eq "--project-file") {
        $projectFile = $args[$index + 1]
    }
    if ($args[$index] -eq "--home") {
        $engramHome = $args[$index + 1]
    }
}
if (-not $projectFile -or -not $engramHome -or -not ($args -contains "readiness")) {
    exit 2
}
$mode = (Get-Content -LiteralPath $projectFile -Raw).Trim()
if ($mode -ne "fixture-report-temp") {
    exit 2
}
[Console]::Out.WriteLine("TEMP=$env:TEMP")
[Console]::Out.WriteLine("TMP=$env:TMP")
exit 0
