<img src="packaging/miaucap.svg" width="128" alt="Logo de MiauCap">

# MiauCap

Capturadora HDMI USB → Discord (webcam virtual o ventana para compartir pantalla), con audio por PipeWire.

## Requisitos (una sola vez, CachyOS)
    sudo pacman -S v4l2loopback-dkms linux-cachyos-headers libpulse \
        gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad intel-media-driver libva-utils
    vainfo | grep JPEG     # debe salir VAProfileJPEGBaseline
(si usas otro kernel de CachyOS, instala sus headers correspondientes)

## Compilar
    cargo build --release

Instalar para tu usuario (con icono en el menú):

    install -Dm755 target/release/miaucap ~/.local/bin/miaucap
    install -Dm644 packaging/miaucap.svg ~/.local/share/icons/hicolor/scalable/apps/miaucap.svg
    install -Dm644 packaging/miaucap.desktop ~/.local/share/applications/miaucap.desktop

AppImage (opcional, necesita appimagetool):

    install -Dm755 target/release/miaucap AppDir/usr/bin/miaucap
    cp packaging/miaucap.svg packaging/miaucap.desktop AppDir/
    ln -sf usr/bin/miaucap AppDir/AppRun
    ARCH=x86_64 appimagetool AppDir MiauCap-x86_64.AppImage

## Uso
- Opción 1: «Crear cámara virtual» (pide contraseña) → Iniciar → en Discord elegir la cámara «MiauCap Cam».
- Opción 2: «Abrir ventana de transmisión» → en Discord Compartir pantalla → Ventanas → «MiauCap Transmisión».
- Audio: solo sale por tus audífonos/bocinas; no hay micrófonos virtuales.
Config en ~/.config/miaucap/config.json
