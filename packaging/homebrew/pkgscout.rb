class Pkgscout < Formula
  desc "Zero-quota upstream fetcher and WinGet manifest engine for winget-pkgs"
  homepage "https://github.com/TejasMate/PkgScout"
  version "0.1.0"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/TejasMate/PkgScout/releases/download/v#{version}/pkgscout-v#{version}-macos-arm64.tar.gz"
      # Replace with the published release archive's SHA-256 digest:
      sha256 "REPLACE_WITH_MACOS_ARM64_SHA256"
    end
    on_intel do
      url "https://github.com/TejasMate/PkgScout/releases/download/v#{version}/pkgscout-v#{version}-macos-x64.tar.gz"
      sha256 "REPLACE_WITH_MACOS_X64_SHA256"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/TejasMate/PkgScout/releases/download/v#{version}/pkgscout-v#{version}-linux-x64.tar.gz"
      sha256 "REPLACE_WITH_LINUX_X64_SHA256"
    end
  end

  def install
    bin.install "pkgscout"
    generate_completions_from_executable(bin/"pkgscout", "complete")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/pkgscout --version")
  end
end
