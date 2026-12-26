$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = '929863f101ce4de76b3b92eb2a37a98fac6af8fa3309584fbb58deae4dffc9a5'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
