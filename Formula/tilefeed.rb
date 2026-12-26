class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.17.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.17.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "92311a98c781e69f760a4ffc55657d78976e8570a2fef0fe002479348a931775"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.17.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "884a75d55f6154f53dc74fefedc1713964210bf896642cbf2c7ca8a595a05111"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.17.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "84b664b88668c80a0f972ced55a5763afb398f53b3cf72506d2a293ad5cd1d2e"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.17.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "6d54161bbe006389210b3b12563babe24570e5b8ef1588c98f66c83be522eef1"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
