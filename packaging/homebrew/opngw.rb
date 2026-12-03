# Homebrew formula of the opngw command line tool. This file is a template: the release workflow
# (.github/workflows/release.yml, scripts/formula.sh) fills the placeholders and writes the result
# to Formula/opngw.rb of benouarets-dev/homebrew-tap.
class Opngw < Formula
  desc "Command-line tool for opngw: browser login, deploy, logs, env and image registry"
  homepage "https://opngw.com"
  version "@VERSION@"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/benouarets-dev/opngw-cli/releases/download/v@VERSION@/opngw-@VERSION@-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA256_aarch64-apple-darwin@"
    end
    on_intel do
      url "https://github.com/benouarets-dev/opngw-cli/releases/download/v@VERSION@/opngw-@VERSION@-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA256_x86_64-apple-darwin@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/benouarets-dev/opngw-cli/releases/download/v@VERSION@/opngw-@VERSION@-aarch64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_aarch64-unknown-linux-musl@"
    end
    on_intel do
      url "https://github.com/benouarets-dev/opngw-cli/releases/download/v@VERSION@/opngw-@VERSION@-x86_64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_x86_64-unknown-linux-musl@"
    end
  end

  def install
    bin.install "opngw"
    # The docker CLI's credential helper is the same binary (ADR-0089); with this link
    # `opngw registry setup` finds it on PATH and creates none.
    bin.install_symlink "opngw" => "docker-credential-opngw"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/opngw --version")
    assert_match version.to_s, shell_output("#{bin}/docker-credential-opngw version")
  end
end
