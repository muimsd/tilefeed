$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = '468d10d6358a3b5677eb862ae9f10cca7f18ab92dbf1f4c6fa1eacf68617b55a'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
