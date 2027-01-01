# Run this template from an elevated PowerShell prompt after installing the
# binary and running `openresponsor.exe init --data-dir ...` once.

$serviceName = "OpenResponsor"
$binary = "C:\Program Files\OpenResponsor\openresponsor.exe"
$dataDir = "C:\ProgramData\OpenResponsor"
$binaryPath = '"{0}" --data-dir "{1}" serve' -f $binary, $dataDir

New-Service `
    -Name $serviceName `
    -DisplayName "OpenResponsor" `
    -Description "Local model API gateway" `
    -BinaryPathName $binaryPath `
    -StartupType Automatic

# Start-Service $serviceName
# Stop-Service $serviceName
# Get-Service $serviceName
