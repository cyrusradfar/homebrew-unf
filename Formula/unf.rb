class Unf < Formula
  desc "Filesystem flight recorder — never lose a file change again"
  homepage "https://unfudged.io"
  license "MIT OR Apache-2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://downloads.unfudged.io/releases/v0.23.0/unf-v0.23.0-aarch64-apple-darwin.tar.gz"
      sha256 "284764641e96e6228762b6ca11d54f93310c23b755fc5eeb1f727deba96f52d5"
    else
      url "https://downloads.unfudged.io/releases/v0.23.0/unf-v0.23.0-x86_64-apple-darwin.tar.gz"
      sha256 "b99072b3bf88ae52c06374fe4df6b1005fe4233955312f12181fb6baee48e9f2"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://downloads.unfudged.io/releases/v0.23.0/unf-v0.23.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "60bd4e0cb4c825af794a9049e8b5de771de87f3fb76e7a802f907a9802d4fd25"
    else
      url "https://downloads.unfudged.io/releases/v0.23.0/unf-v0.23.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "ef197b6d15ebf9814a92d290e3158b9c8636303d30f5be4c3d361dab32cf18f4"
    end
  end

  def install
    bin.install "unf"
  end

  def caveats
    <<~EOS
      To start watching a project:
        cd /path/to/project && unf watch

      This automatically installs a LaunchAgent for auto-start on login.
      For the desktop app:
        brew install --cask cyrusradfar/unf/unfudged
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/unf --version")
  end
end
