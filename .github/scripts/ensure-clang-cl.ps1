# Locate the runner-provided clang-cl for aws-lc-sys Windows ARM64 assembly,
# fail early with a clear message if it is missing, and put it on PATH.
$ErrorActionPreference = "Stop"

$candidates = @()
$onPath = Get-Command clang-cl.exe -ErrorAction SilentlyContinue | Select-Object -First 1
if ($onPath) {
    $candidates += $onPath.Source
}

$programFiles = @($env:ProgramFiles, ${env:ProgramFiles(x86)}) | Where-Object { $_ }
foreach ($root in $programFiles) {
    if (-not (Test-Path -LiteralPath $root)) { continue }
    $candidates += (Join-Path $root "LLVM\bin\clang-cl.exe")
    $vsRoot = Join-Path $root "Microsoft Visual Studio"
    if (Test-Path -LiteralPath $vsRoot) {
        foreach ($year in @("18", "2022", "2019")) {
            foreach ($edition in @("Enterprise", "Professional", "Community", "BuildTools")) {
                foreach ($arch in @("ARM64", "x64")) {
                    $candidates += (Join-Path $vsRoot "$year\$edition\VC\Tools\Llvm\$arch\bin\clang-cl.exe")
                }
            }
        }
    }
}

if (${env:ProgramFiles(x86)}) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path -LiteralPath $vswhere) {
        $installPaths = & $vswhere -all -products * -property installationPath 2>$null
        foreach ($installPath in $installPaths) {
            if (-not $installPath) { continue }
            foreach ($arch in @("ARM64", "x64")) {
                $candidates += (Join-Path $installPath "VC\Tools\Llvm\$arch\bin\clang-cl.exe")
            }
        }
    }
}

$clangClPath = $candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
if (-not $clangClPath) {
    throw "clang-cl.exe is required for aws-lc-sys Windows ARM64 assembly but was not found; install the LLVM/Clang component"
}

$binDir = Split-Path -Parent $clangClPath
if ($env:GITHUB_PATH -and (($env:PATH -split ';') -notcontains $binDir)) {
    $binDir | Out-File -FilePath $env:GITHUB_PATH -Append -Encoding utf8
}
& $clangClPath --version
if ($LASTEXITCODE -ne 0) {
    throw "clang-cl failed to run: $clangClPath"
}
