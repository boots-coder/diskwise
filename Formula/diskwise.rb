class Diskwise < Formula
  desc "See what fills your Mac's disk and what deleting it would really free"
  homepage "https://github.com/boots-coder/diskwise"
  # The release workflow rewrites the next two lines when a version tag is pushed.
  url "https://github.com/boots-coder/diskwise/releases/download/v0.1.0/diskwise-0.1.0-macos-universal.tar.gz"
  sha256 "1e1ee21de8ef9270e955a11b41d3c462e82e10f2d3b100d7f7349fb64edd137f"
  license "MIT"

  depends_on :macos

  def install
    bin.install "diskwise"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/diskwise --version")
    # The demo runs on a made-up disk, so it needs no access to real files.
    output = shell_output("#{bin}/diskwise demo --report --lang en")
    assert_match "Safe to delete", output
    assert_match "72.4 GB", output
  end
end
