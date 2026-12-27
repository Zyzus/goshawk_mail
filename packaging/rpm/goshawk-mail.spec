%global debug_package %{nil}

Name:           goshawk-mail
Version:        %{goshawk_version}
Release:        1%{?dist}
Summary:        Desktop mail and calendar client
License:        MIT OR Apache-2.0
URL:            https://github.com/Zyzus/goshawk_mail
Requires:       hicolor-icon-theme
Requires:       xdg-utils

%description
Goshawk is a desktop mail and calendar client.

%prep
cp "$GOSHAWK_PACKAGE_ROOT/LICENSE-MIT" "$GOSHAWK_PACKAGE_ROOT/LICENSE-APACHE" .

%build

%install
install -Dm755 "$GOSHAWK_PACKAGE_ROOT/target/release/goshawk" "%{buildroot}%{_bindir}/goshawk"
install -Dm755 "$GOSHAWK_PACKAGE_ROOT/target/release/goshawk-background" "%{buildroot}%{_bindir}/goshawk-background"
install -Dm644 "$GOSHAWK_PACKAGE_ROOT/packaging/io.github.zyzus.goshawk.desktop" "%{buildroot}%{_datadir}/applications/io.github.zyzus.goshawk.desktop"
install -Dm644 "$GOSHAWK_PACKAGE_ROOT/icons/goshawk.png" "%{buildroot}%{_datadir}/icons/hicolor/256x256/apps/goshawk.png"
install -Dm644 "$GOSHAWK_PACKAGE_ROOT/icons/goshawk.svg" "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/goshawk.svg"

%files
%{_bindir}/goshawk
%{_bindir}/goshawk-background
%{_datadir}/applications/io.github.zyzus.goshawk.desktop
%{_datadir}/icons/hicolor/256x256/apps/goshawk.png
%{_datadir}/icons/hicolor/scalable/apps/goshawk.svg
%license LICENSE-MIT LICENSE-APACHE
