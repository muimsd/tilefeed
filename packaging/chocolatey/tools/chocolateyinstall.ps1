$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = "$(Split-Path -Parent $MyInvocation.MyCommand.Definition)"
  url64bit       = "https://github.com/muimsd/tilefeed/releases/download/v$($env:ChocolateyPackageVersion)/tilefeed-x86_64-pc-windows-msvc.zip"
  checksum64     = 'd976c282f347adf7af16d2a906914115cc6027e8894cb3b663d350db85462eb6'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs
