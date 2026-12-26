class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.16.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.16.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "237d3c48d3c0dc682188b8570ab153a30c69fe8739d304dc672ffc87724f42f8"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.16.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "6f958e44689b9fc75ccd397c071394731699ac9973d41582cfd05740605e002a"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.16.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "60040c21c6d98932dca3855bb354c0d341101c7f0e3d6764ef4f2233a65cff62"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.16.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5d29de839bf6e2e4f57f6cc33aba128381c1cbf37512cfb2939bfd1371e8d456"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
