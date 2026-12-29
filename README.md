# Azahar PDF Reader

Lector de PDF ligero y multiplataforma (Windows, macOS, Linux) escrito en **Rust puro**, con motor propio preparado para competir en [**PDF-Arena**](https://pdf-arena.com/), soporte de **firma electrónica** (PAdES-B / PKCS#7) y arquitectura **multiidioma** extensible (`es`, `en`).

## Características

- **Motor PDF propio (`velopdf-engine`)**
  - Escrito en Rust puro y 100 % seguro en memoria (sin código inseguro ni dependencias como MuPDF o PDFium).
  - Aritmética verificada y límites defensivos frente a PDFs malformados/hostiles (ciclos de árbol `/Pages`, cadenas `/Prev` cíclicas, bombas de descompresión, anidamientos profundos).
  - Parser de tablas `xref` clásicas, híbridas (`/XRefStm`), flujos `xref` (PDF 1.5+) y `ObjStm`.
  - Filtros: `FlateDecode` (vía `flate2`/`zlib-rs`, con predictores TIFF y PNG), `ASCIIHexDecode`, `ASCII85Decode`, `RunLengthDecode`, `LZWDecode`, `CCITTFaxDecode` (G3 1-D y G4 2-D propios), `JBIG2Decode` (vía `hayro-jbig2`), `JPXDecode` (vía `hayro-jpeg2000`) y `DCTDecode` (JPEG).
  - Descifrado estándar RC4-40/128 y AES-128-CBC (V1–V4 / R2–R4).
  - Geometría en `f64`, curvas Bézier adaptativas, trazos de longitud cero con remate redondo (`helipuerto`), proporción de tinta en guiones subpíxel (`guiones`), máscaras de recorte encadenadas en lotes paralelos (`ClipMask`), grupos de transparencia aislados y no aislados (incluyendo knockout anidado) y modos de mezcla PDF.
  - Rasterizador analítico con supersampling vertical 4× y renderizado paralelo por bandas con `rayon`.
  - Sombreados Type 1–7 (Function-based, Axial, Radial, Free-Form, Lattice, Coons y Tensor-Product) y compilador/VM PostScript Type 4 acotado.
  - Fuentes TrueType/OpenType/CFF/Type 1/Type 3 embebidas (`ttf-parser`), 14 fuentes estándar (`pdf-standard-fonts`, derivadas de PDFium), sustitución de fuentes del sistema y pintado de apariencias de anotaciones (`/AP /N`, incluyendo sellos de firma visible).

- **Adaptador para PDF-Arena (`velopdf-arena`)**
  - Implementa exactamente el protocolo de `medir/adaptadores/comun.h` (`motor`, `abrir`, `pagina`, salida PPM `P6` fuera del temporizador).
  - Ficha lista en [`arena/azahar.json`](arena/azahar.json) e instrucciones en [`arena/README.md`](arena/README.md).

- **Firma electrónica (`velopdf-sign`)**
  - Carga de certificados `.p12`/`.pfx` (RSA y ECDSA P-256/P-384) y generador de `.p12` de prueba integrado.
  - Firmado mediante **actualización incremental** (preserva los bytes originales y firmas previas):
    - **PAdES-B (`ETSI.CAdES.detached`)** con atributo `id-aa-signingCertificateV2`.
    - **PKCS#7 Detached (`adbe.pkcs7.detached`)**.
    - Sello visible opcional en la página actual (`/AP /N`).
  - Verificación criptográfica completa de `/ByteRange`, `messageDigest` y firma CMS (RSA/ECDSA).

- **Multiidioma (`velopdf-i18n`)**
  - Incluye español (`es`) e inglés (`en`) integrados con detección automática del idioma del sistema y cambio en caliente.
  - Extensible cargando archivos JSON externos (`Translator::from_file`).

- **Aplicación de escritorio ligera (`velopdf-app`)**
  - Interfaz nativa multiplataforma con `egui`/`eframe` (sin WebView ni Electron).
  - Icono oficial de **Azahar PDF Reader** integrado en el ejecutable (`.rsrc`), la ventana y la pantalla de inicio.
  - Worker de renderizado asíncrono con caché LRU para navegación fluida.
  - Arrastrar y soltar `.pdf`, atajos de teclado (`Ctrl+O`, `Ctrl+/-`, `Ctrl+0`, `RePág/AvPág`, `Inicio/Fin`), miniaturas, propiedades, panel de firmas, diálogo de firma y tema claro/oscuro.

## Compilación y uso

```sh
# Ejecutar tests de todo el workspace
cargo test --workspace

# Compilar binarios release optimizados
cargo build --release -p velopdf-arena -p velopdf-app

# Ejecutar el adaptador de PDF-Arena
./target/release/velopdf-arena documento.pdf 1000 salida 1

# Abrir el lector de escritorio
./target/release/azahar-pdf-reader documento.pdf
```

## Estructura del workspace

- `crates/velopdf-engine` — Motor PDF puro en Rust
- `crates/velopdf-arena` — Adaptador CLI para PDF-Arena
- `crates/velopdf-i18n` — Traducciones tipadas (`es`, `en` + JSON externos)
- `crates/velopdf-sign` — Firma electrónica PAdES-B / PKCS#7 y verificación
- `crates/velopdf-app` — Interfaz de escritorio ligera (`egui`/`eframe`)
- `arena/` — metadatos de Azahar y guía de envío a PDF-Arena

## Licencia y avisos de terceros

[MIT](LICENSE) — Ver [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) para los avisos de licencia de componentes de terceros (`hayro-jbig2`, `hayro-jpeg2000`, `pdf-standard-fonts`/PDFium, `zlib-rs`, etc.).
