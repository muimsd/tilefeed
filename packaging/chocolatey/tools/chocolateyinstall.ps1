$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = 'f09dfa6b5dc953a39fba9d34bbd58331cb46d8d84185cca4a6bb9adb6cdcfdcc'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
