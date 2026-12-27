class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.19.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.19.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "579bff6bb496b6f3ef4fd73872f28554cdc45040d79b892f580773cd1c98b18f"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.19.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "18853b1edd9e62212e18b1296581b8b1ab2c32539f7577a1a98c7738b4306cca"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.19.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "8bee39848da7d9afdd419686abf76ce7777df7813928b83dfbbef77c17428318"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.19.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "320f0814b97408153e8ffb29832c62d225045e4115c4b8ff997017762832e18e"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
