class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.14.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.14.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "6010ab0918171202839ec9ed2abc149aef2c3c90a58581d7a12b133a3380c2f6"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.14.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "1d01594709c846a0e3547db5ef5151e86d75e5605f2d15cf6845594868dd947e"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.14.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a84794281f00f86e9c50132df4f2c29fb643b06c819fdc3880e9e73c005ee016"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.14.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "dafbcc5432f7d3d003c38672b8b319ce510131af776dfd3628e9f84b4f696986"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
