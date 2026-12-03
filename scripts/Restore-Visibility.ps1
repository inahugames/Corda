$ErrorActionPreference = 'Stop'
$exe = Join-Path $PSScriptRoot '..\corda.exe'
$process = Start-Process -FilePath $exe -ArgumentList 'restore' -Wait -PassThru -NoNewWindow
if ($process.ExitCode -ne 0) { throw 'Restore failed. Exit every Corda instance and run corda restore from a terminal to see details. Do not delete the recovery journal.' }
