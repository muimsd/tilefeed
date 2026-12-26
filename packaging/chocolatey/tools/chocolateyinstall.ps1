$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = '9b32ddf0b420d691dcb3c2e7d4029a5206ff1e407bd7b4ec6b7b368efa29e79c'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
