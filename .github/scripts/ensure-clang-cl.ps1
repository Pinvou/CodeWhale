# Locate the runner-provided clang-cl for aws-lc-sys Windows ARM64 assembly,
# fail early with a clear message if it is missing, and put it on PATH.
$ErrorActionPreference = "Stop"

# This script only serves the aarch64-pc-windows-msvc build leg. aws-lc-sys's
# default Windows `cc` builder passes --target, so the real risks are having
# no ARM64-capable driver at all (e.g. only an emulated x64 clang-cl on an
# ARM64 runner, or a CMake-forced build relying on the default triple). Fail
# early if no driver defaults to ARM64 and put the selected one first on PATH.
function Get-ClangClTarget([string]$Path) {
    try {
        $output = & $Path --version 2>$null
    } catch {
        return $null
    }
    if ($LASTEXITCODE -ne 0) { return $null }
    $targetLine = $output | Select-String -Pattern '^Target:\s*(.+?)\s*$'
    if ($targetLine) { return $targetLine.Matches[0].Groups[1].Value }
    return $null
}

$candidates = @()
$onPath = Get-Command clang-cl.exe -All -ErrorAction SilentlyContinue
foreach ($cmd in $onPath) {
    $candidates += $cmd.Source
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
        # vswhere -requires matches full catalog component IDs exactly; the
        # short form "VC.Llvm.Clang" matches nothing.
        $installPaths = & $vswhere -all -products * -requires Microsoft.VisualStudio.Component.VC.Llvm.Clang -property installationPath 2>$null
        foreach ($installPath in $installPaths) {
            if (-not $installPath) { continue }
            foreach ($arch in @("ARM64", "x64")) {
                $candidates += (Join-Path $installPath "VC\Tools\Llvm\$arch\bin\clang-cl.exe")
            }
        }
    }
}

$selected = $null
$inspected = @()
foreach ($candidate in ($candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -Unique)) {
    $target = Get-ClangClTarget $candidate
    if ($target) {
        $inspected += "$candidate [$target]"
        # Anchor the triple so an ARM64EC-default driver ("arm64ec-pc-
        # windows-msvc") is rejected: it cannot build classic ARM64 asm.
        if ($target -match '(?i)^(aarch64|arm64)-') {
            $selected = $candidate
            break
        }
    } else {
        $inspected += "$candidate [unrunnable]"
    }
}
if (-not $selected) {
    $found = if ($inspected.Count -gt 0) { $inspected -join '; ' } else { "no clang-cl.exe found on PATH, in LLVM/Visual Studio installs, or via vswhere" }
    throw "clang-cl.exe targeting aarch64-pc-windows-msvc is required for aws-lc-sys Windows ARM64 assembly but was not found. Candidates inspected: $found. Install the LLVM/Clang component for ARM64 (the LLVM ARM64 build, or the VS 'C++ Clang Compiler for ARM64' component)."
}

$clangClPath = $selected
$binDir = Split-Path -Parent $clangClPath
if ($env:GITHUB_PATH) {
    $binDir | Out-File -FilePath $env:GITHUB_PATH -Append -Encoding utf8
}
& $clangClPath --version
if ($LASTEXITCODE -ne 0) {
    throw "clang-cl failed to run: $clangClPath"
}
Write-Host "Selected $clangClPath (Target: $(Get-ClangClTarget $clangClPath))"
