class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.15.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.15.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "9e99946e69366220671bb1030ffd9d67c591ee61e78cd01aa8591031ff99ad7b"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.15.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "a23fbfcd14a79793a7f1f55e546ab29c09342cde08e9a66af0ca925cf59a0a76"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.15.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "fc8e2961dbe7b96b20a628dad7aeb0c35b609544c84e27c58ba45b47ecc1d438"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.15.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "815b7affd9ced99bcdde227ae2ccf0be0dd90dec7ba7218ce8c3e52a7a06aa4b"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
