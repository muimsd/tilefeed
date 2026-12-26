class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.18.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.18.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "4d919ff1eaaee01e356a9d6f51b89141555755a6144cb0be8cbe366f44e83d86"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.18.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "e24aa64c8bdcf813df125dc209928c61881e9e1789e2bc4a15026347e08fe958"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.18.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "6678d472ae753fdd048e87bae54668c55a6ad6856c53e657ec7277d27ae1160c"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.18.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "3590442fbb3d5de3c71a539910babbd861c8c862b49e875e47fa9b5dc41251df"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
