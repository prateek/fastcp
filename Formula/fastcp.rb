class Fastcp < Formula
  desc "Fast cp-like utility with CoW fast paths"
  homepage "https://github.com/prateek/fastcp"
  url "https://github.com/prateek/fastcp/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "REPLACE_WITH_RELEASE_TARBALL_SHA256"
  license "MIT"

  head "https://github.com/prateek/fastcp.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    (testpath/"src.txt").write("hello")
    system bin/"fastcp", "src.txt", "dst.txt"
    assert_equal "hello", (testpath/"dst.txt").read
  end
end
