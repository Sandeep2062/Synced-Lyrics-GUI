#!/usr/bin/env bash
set -euo pipefail

# Synced Lyrics GUI - Linux Package Builder (.deb, .rpm, .AppImage, and portable .tar.gz)
VERSION="${1:-1.6.0}"
TARGET_DIR="${2:-target/release}"
OUTPUT_DIR="${3:-dist}"

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

echo "Building Linux packages for Synced Lyrics v${VERSION}..."
mkdir -p "${OUTPUT_DIR}"

BUILD_DIR="build/linux"
rm -rf "${BUILD_DIR}"
mkdir -p "${BUILD_DIR}"

BINARY_PATH="${TARGET_DIR}/lyrics-desktop"
if [[ ! -f "${BINARY_PATH}" ]]; then
    echo "Error: Binary not found at ${BINARY_PATH}" >&2
    exit 1
fi
CLI_PATH="${TARGET_DIR}/synced-lyrics-cli"
if [[ ! -f "${CLI_PATH}" ]]; then
    echo "Error: CLI binary not found at ${CLI_PATH} (build -p lyrics-cli too)" >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# 1. Portable .tar.gz
# ---------------------------------------------------------------------------
echo "Packaging portable tar.gz..."
PORTABLE_STAGE="${BUILD_DIR}/synced-lyrics-${VERSION}-linux-x86_64"
mkdir -p "${PORTABLE_STAGE}"
cp "${BINARY_PATH}" "${PORTABLE_STAGE}/synced-lyrics"
chmod +x "${PORTABLE_STAGE}/synced-lyrics"
cp "${CLI_PATH}" "${PORTABLE_STAGE}/synced-lyrics-cli"
chmod +x "${PORTABLE_STAGE}/synced-lyrics-cli"
cp packaging/linux/synced-lyrics.desktop "${PORTABLE_STAGE}/"
cp assets/icon.png "${PORTABLE_STAGE}/synced-lyrics.png"
cp LICENSE "${PORTABLE_STAGE}/"
cp README.md "${PORTABLE_STAGE}/"

# Add portable runner script
cat > "${PORTABLE_STAGE}/run.sh" <<'EOF'
#!/usr/bin/env bash
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export SYNCED_LYRICS_PORTABLE=1
exec "${HERE}/synced-lyrics" "$@"
EOF
chmod +x "${PORTABLE_STAGE}/run.sh"

tar -czf "${OUTPUT_DIR}/Synced-Lyrics-linux-x86_64-portable.tar.gz" -C "${BUILD_DIR}" "synced-lyrics-${VERSION}-linux-x86_64"

# ---------------------------------------------------------------------------
# 2. Debian / Ubuntu .deb package
# ---------------------------------------------------------------------------
echo "Packaging Debian package (.deb)..."
DEB_STAGE="${BUILD_DIR}/synced-lyrics_${VERSION}_amd64"
mkdir -p "${DEB_STAGE}/DEBIAN"
mkdir -p "${DEB_STAGE}/usr/bin"
mkdir -p "${DEB_STAGE}/usr/share/applications"
mkdir -p "${DEB_STAGE}/usr/share/icons/hicolor/512x512/apps"
mkdir -p "${DEB_STAGE}/usr/share/doc/synced-lyrics"

cp "${BINARY_PATH}" "${DEB_STAGE}/usr/bin/synced-lyrics"
chmod +x "${DEB_STAGE}/usr/bin/synced-lyrics"
cp "${CLI_PATH}" "${DEB_STAGE}/usr/bin/synced-lyrics-cli"
chmod +x "${DEB_STAGE}/usr/bin/synced-lyrics-cli"

cp packaging/linux/synced-lyrics.desktop "${DEB_STAGE}/usr/share/applications/"
# The .deb installs /usr/bin/synced-lyrics, so winit/Slint derive an app_id and
# WM_CLASS of "synced-lyrics"; the dock only matches the entry when it agrees.
sed -i 's/^StartupWMClass=.*/StartupWMClass=synced-lyrics/' \
    "${DEB_STAGE}/usr/share/applications/synced-lyrics.desktop"
cp assets/icon.png "${DEB_STAGE}/usr/share/icons/hicolor/512x512/apps/synced-lyrics.png"
cp LICENSE "${DEB_STAGE}/usr/share/doc/synced-lyrics/copyright"
cp README.md "${DEB_STAGE}/usr/share/doc/synced-lyrics/"

cat > "${DEB_STAGE}/DEBIAN/control" <<EOF
Package: synced-lyrics
Version: ${VERSION}
Section: sound
Priority: optional
Architecture: amd64
Maintainer: Synced Lyrics GUI contributors <https://github.com/Sandeep2062/Synced-Lyrics-GUI>
Depends: libc6, libasound2t64 | libasound2, libfontconfig1, libxkbcommon0
Description: Blazing-fast desktop application for synchronized LRC lyrics
 A lightweight, high-performance native Slint/Rust desktop application for
 managing, searching, and downloading synchronized and plain-text lyrics for
 local music libraries.
EOF

dpkg-deb --build --root-owner-group "${DEB_STAGE}" "${OUTPUT_DIR}/Synced-Lyrics-linux-amd64.deb"

# ---------------------------------------------------------------------------
# 3. Fedora / RHEL .rpm package
# ---------------------------------------------------------------------------
# The RPM is built with rpmbuild against a private top-level directory so the
# system's rpmbuild tree is never touched. Failures are fatal: CI should notice
# a broken spec instead of silently shipping a release without the RPM.
echo "Packaging RPM package (.rpm)..."
if ! command -v rpmbuild &>/dev/null; then
    echo "Error: rpmbuild not found. Install the 'rpm' and 'rpm-build' packages" >&2
    echo "       (Debian/Ubuntu: sudo apt-get install rpm) to build the .rpm." >&2
    exit 1
fi

RPM_TOP="${BUILD_DIR}/rpmbuild"
RPM_SOURCES="${RPM_TOP}/SOURCES"
RPM_SPECS="${RPM_TOP}/SPECS"
mkdir -p "${RPM_SOURCES}" "${RPM_SPECS}"

cp "${BINARY_PATH}" "${RPM_SOURCES}/synced-lyrics"
chmod +x "${RPM_SOURCES}/synced-lyrics"
cp "${CLI_PATH}" "${RPM_SOURCES}/synced-lyrics-cli"
chmod +x "${RPM_SOURCES}/synced-lyrics-cli"
cp packaging/linux/synced-lyrics.desktop "${RPM_SOURCES}/synced-lyrics.desktop"
# The RPM installs /usr/bin/synced-lyrics, so the desktop entry must advertise
# the matching app_id / WM_CLASS for the dock to associate the running window.
sed -i 's/^StartupWMClass=.*/StartupWMClass=synced-lyrics/' \
    "${RPM_SOURCES}/synced-lyrics.desktop"
cp assets/icon.png "${RPM_SOURCES}/synced-lyrics.png"
cp LICENSE "${RPM_SOURCES}/LICENSE"
cp README.md "${RPM_SOURCES}/README.md"

cat > "${RPM_SPECS}/synced-lyrics.spec" <<EOF
%global _build_id_links none
%global __os_install_post %{nil}

Name:           synced-lyrics
Version:        ${VERSION}
Release:        1%{?dist}
Summary:        Blazing-fast desktop application for synchronized LRC lyrics
License:        CC-BY-NC-4.0
URL:            https://github.com/Sandeep2062/Synced-Lyrics-GUI
BuildArch:      x86_64
Requires:       alsa-lib, fontconfig, libxkbcommon

%description
A lightweight, high-performance native Slint/Rust desktop application for
managing, searching, and downloading synchronized and plain-text lyrics for
local music libraries.

%install
mkdir -p %{buildroot}/usr/bin
mkdir -p %{buildroot}/usr/share/applications
mkdir -p %{buildroot}/usr/share/icons/hicolor/512x512/apps
mkdir -p %{buildroot}/usr/share/doc/synced-lyrics
install -m 0755 %{_sourcedir}/synced-lyrics %{buildroot}/usr/bin/synced-lyrics
install -m 0755 %{_sourcedir}/synced-lyrics-cli %{buildroot}/usr/bin/synced-lyrics-cli
install -m 0644 %{_sourcedir}/synced-lyrics.desktop %{buildroot}/usr/share/applications/synced-lyrics.desktop
install -m 0644 %{_sourcedir}/synced-lyrics.png %{buildroot}/usr/share/icons/hicolor/512x512/apps/synced-lyrics.png
install -m 0644 %{_sourcedir}/LICENSE %{buildroot}/usr/share/doc/synced-lyrics/LICENSE
install -m 0644 %{_sourcedir}/README.md %{buildroot}/usr/share/doc/synced-lyrics/README.md

%files
/usr/bin/synced-lyrics
/usr/bin/synced-lyrics-cli
/usr/share/applications/synced-lyrics.desktop
/usr/share/icons/hicolor/512x512/apps/synced-lyrics.png
/usr/share/doc/synced-lyrics/LICENSE
/usr/share/doc/synced-lyrics/README.md

%changelog
EOF

rpmbuild -bb --target x86_64 \
    --define "_topdir ${PWD}/${RPM_TOP}" \
    "${RPM_SPECS}/synced-lyrics.spec"

RPM_BUILT="$(find "${RPM_TOP}/RPMS/x86_64" -maxdepth 1 -name '*.rpm' -print -quit 2>/dev/null || true)"
if [[ -z "${RPM_BUILT}" ]]; then
    echo "Error: rpmbuild produced no RPM under ${RPM_TOP}/RPMS/x86_64" >&2
    exit 1
fi
cp "${RPM_BUILT}" "${OUTPUT_DIR}/Synced-Lyrics-linux-x86_64.rpm"

# ---------------------------------------------------------------------------
# 4. Universal .AppImage
# ---------------------------------------------------------------------------
echo "Packaging AppImage..."
APP_DIR="${BUILD_DIR}/AppDir"
mkdir -p "${APP_DIR}/usr/bin"
mkdir -p "${APP_DIR}/usr/share/applications"
mkdir -p "${APP_DIR}/usr/share/icons/hicolor/512x512/apps"

# synced-lyrics.desktop declares Exec=synced-lyrics, so the payload binary must
# live at AppDir/usr/bin/synced-lyrics. A lyrics-desktop symlink keeps the old
# name working for anyone who looks for it.
cp "${BINARY_PATH}" "${APP_DIR}/usr/bin/synced-lyrics"
chmod +x "${APP_DIR}/usr/bin/synced-lyrics"
cp "${CLI_PATH}" "${APP_DIR}/usr/bin/synced-lyrics-cli"
chmod +x "${APP_DIR}/usr/bin/synced-lyrics-cli"
ln -sf synced-lyrics "${APP_DIR}/usr/bin/lyrics-desktop"
cp packaging/linux/synced-lyrics.desktop "${APP_DIR}/synced-lyrics.desktop"
cp packaging/linux/synced-lyrics.desktop "${APP_DIR}/usr/share/applications/synced-lyrics.desktop"
cp assets/icon.png "${APP_DIR}/synced-lyrics.png"
cp assets/icon.png "${APP_DIR}/usr/share/icons/hicolor/512x512/apps/synced-lyrics.png"

# AppRun launcher script
cat > "${APP_DIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
HERE="$(dirname "$(readlink -f "${0}")")"
export PATH="${HERE}/usr/bin:${PATH}"
export LD_LIBRARY_PATH="${HERE}/usr/lib:${LD_LIBRARY_PATH:-}"
exec "${HERE}/usr/bin/synced-lyrics" "$@"
EOF
chmod -R a+rX "${APP_DIR}"
chmod a+rx "${APP_DIR}/AppRun" "${APP_DIR}/usr/bin/synced-lyrics"

# Download appimagetool if not already on PATH. A failed download is fatal:
# a missing tool must not produce a release without an AppImage.
APPIMAGETOOL="$(command -v appimagetool || true)"
if [[ -z "${APPIMAGETOOL}" ]]; then
    echo "Downloading appimagetool..."
    APPIMAGETOOL="${BUILD_DIR}/appimagetool"
    curl -fsSL -o "${APPIMAGETOOL}" "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
    chmod +x "${APPIMAGETOOL}"
fi

# APPIMAGE_EXTRACT_AND_RUN=1 lets the tool run on hosts without FUSE (CI
# containers); failures stay fatal so packaging problems are visible.
APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 "${APPIMAGETOOL}" "${APP_DIR}" "${OUTPUT_DIR}/Synced-Lyrics-linux-x86_64.AppImage"

echo "Linux packaging complete in ${OUTPUT_DIR}:"
ls -la "${OUTPUT_DIR}"
