$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = '93b118d6d80e4bf7d8fc1b982ee5c10179e85c6f7f6cc4e7470fc63c1725d1a4'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
