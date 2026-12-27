$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = 'ad7a0deded8923911d9cd389dd995b001fd56eeaadcbe42e44226eefd26d03e1'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
