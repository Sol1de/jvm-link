param(
    [Parameter(Mandatory = $true)][string]$JavaHome,
    [ValidateSet('8', '17', '21')][string]$ExpectedJava = '21',
    [string]$JavacHome = '',
    [switch]$Jvmti,
    [switch]$Release
)
$ErrorActionPreference = 'Stop'
$projectRoot = (Resolve-Path "$PSScriptRoot\..\..").Path
$outputDir = Join-Path $projectRoot "target\java-host\java$ExpectedJava"
New-Item -ItemType Directory -Force -Path $outputDir | Out-Null

$featureArgs = @()
if ($Jvmti) { $featureArgs = @('--features', 'jvmti-checks') }
if ($Release) { $featureArgs += '--release' }
$profile = if ($Release) { 'release' } else { 'debug' }
cargo build --locked --manifest-path "$PSScriptRoot\Cargo.toml" --target-dir "$projectRoot\target" @featureArgs
if ($LASTEXITCODE -ne 0) { throw 'Technical JNI adapter build failed' }
$compilerHome = if ($JavacHome) { $JavacHome } else { $JavaHome }
$javacArgs = @()
if ($JavacHome) {
    $javacVersion = (& { $ErrorActionPreference = 'Continue'; & "$compilerHome\bin\javac.exe" -version 2>&1 } | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'Technical Java compiler version check failed' }
    if ($javacVersion -notmatch '(?m)^javac 1\.8\.') {
        $javacArgs += @('--release', $ExpectedJava, '-Xlint:-options')
    }
}
& "$compilerHome\bin\javac.exe" @javacArgs -d $outputDir "$PSScriptRoot\DiscoveryHost.java"
if ($LASTEXITCODE -ne 0) { throw 'Technical Java host compilation failed' }
& "$JavaHome\bin\java.exe" -Xcheck:jni -cp $outputDir DiscoveryHost "$projectRoot\target\$profile\jvm_link_discovery_host.dll" $ExpectedJava
if ($LASTEXITCODE -ne 0) { throw "Real Java $ExpectedJava JVM discovery check failed" }
