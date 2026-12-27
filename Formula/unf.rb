class Unf < Formula
  desc "Filesystem flight recorder — never lose a file change again"
  homepage "https://unfudged.io"
  license "MIT OR Apache-2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://downloads.unfudged.io/releases/v0.22.0/unf-v0.22.0-aarch64-apple-darwin.tar.gz"
      sha256 "4d3a9eac0ccca97200d94da7af9b24152e430a9ee79a1f70932bb28273f03d9b"
    else
      url "https://downloads.unfudged.io/releases/v0.22.0/unf-v0.22.0-x86_64-apple-darwin.tar.gz"
      sha256 "3edd606212f36190575c3ed475588583db06c642e729fb3e6971882449252adf"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://downloads.unfudged.io/releases/v0.22.0/unf-v0.22.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "2f58416c61867da9bc6b10329054be2d6c685f894135b6d2973a013e88237297"
    else
      url "https://downloads.unfudged.io/releases/v0.22.0/unf-v0.22.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "30feab262c7e1ee260b91ff162cb1ab3a34c6b0117cc8ec7fd0a91895c5bb775"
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
