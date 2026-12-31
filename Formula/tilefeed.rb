class Tilefeed < Formula
  desc "Dynamic vector tiles from PostGIS and GDAL files"
  homepage "https://github.com/muimsd/tilefeed"
  version "0.20.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.20.0/tilefeed-aarch64-apple-darwin.tar.gz"
      sha256 "876093a211b6c5664d588d70eedf6d7c5f23410db5dfa582f2cfac0e8994a6b9"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.20.0/tilefeed-x86_64-apple-darwin.tar.gz"
      sha256 "0d03ccaed64055bd7e252b291b0aa7a19ecddbff3265d969c467e0c9d1dc451c"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.20.0/tilefeed-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "9cdaa055bfe505482ac25f64f2df18236e1f43f2a0007d6c7b7dc6067fb9a2ff"
    end
    on_intel do
      url "https://github.com/muimsd/tilefeed/releases/download/v0.20.0/tilefeed-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "1fdf48d84ac652b58bdcde584585352ae771e73acc9b01d77af19ca8e2a9b138"
    end
  end

  def install
    bin.install "tilefeed"
  end

  test do
    assert_match "tilefeed", shell_output("#{bin}/tilefeed --help")
  end
end
