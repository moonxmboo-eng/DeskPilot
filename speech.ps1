$ErrorActionPreference = 'Stop'
$compiler = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$lib = Join-Path $env:SystemRoot 'Microsoft.NET\assembly\GAC_MSIL\System.Speech'
$speech = Get-ChildItem -LiteralPath $lib -Filter 'System.Speech.dll' -Recurse -File | Select-Object -First 1
if (-not $speech) { throw 'Missing System.Speech.dll' }
$source = Join-Path $PSScriptRoot 'DeskPilotSpeech.cs'
$output = Join-Path $PSScriptRoot 'DeskPilotSpeech.exe'
& $compiler /nologo /platform:x64 /optimize+ "/reference:$($speech.FullName)" "/out:$output" $source
if ($LASTEXITCODE -ne 0) { throw 'Failed to build the synthetic audio test helper' }
