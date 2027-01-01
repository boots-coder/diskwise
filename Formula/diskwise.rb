class Diskwise < Formula
  desc "See what fills your Mac's disk and what deleting it would really free"
  homepage "https://github.com/boots-coder/diskwise"
  # The release workflow rewrites the next two lines when a version tag is pushed.
  url "https://github.com/boots-coder/diskwise/releases/download/v0.1.1/diskwise-0.1.1-macos-universal.tar.gz"
  sha256 "38f69b1fceb408e3bffb65531afdc47a01b1b6647ba50650cea4e9ddae9f46c8"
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
