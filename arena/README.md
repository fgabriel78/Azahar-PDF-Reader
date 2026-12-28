# Integración de VeloPDF con PDF-Arena

Este directorio contiene la ficha (`velopdf.json`) lista para enviar un Pull Request a [`devruso-php-caca/pdf-arena`](https://github.com/devruso-php-caca/pdf-arena).

## Protocolo del adaptador

El binario `velopdf-arena` implementa exactamente el protocolo común definido en `medir/adaptadores/comun.h`:

```text
velopdf-arena FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]
```

Emite una línea JSON por paso con `flush()` inmediato a `stdout`:

```json
{"paso":"motor","nombre":"VeloPDF","version":"0.1.0"}
{"paso":"abrir","s":0.002140,"paginas":1}
{"paso":"pagina","n":1,"s":0.008420,"pt":[612.000,792.000],"px":[773,1000]}
```

La escritura del archivo `PREFIJO_pN.ppm` (formato binario `P6`) queda fuera de la medición de tiempo `s`.

## Compilación en la arena

```sh
cargo build --release -p velopdf-arena
```

En `medir/arena.py` puedes añadir el paso de compilación instalando desde tu etiqueta/commit fijado:

```sh
cargo install --git https://github.com/<tu-usuario>/velopdf --tag v0.1.0 --bin velopdf-arena --locked
```

## Probar localmente contra la suite de PDF-Arena

```sh
git clone https://github.com/devruso-php-caca/pdf-arena
cd pdf-arena
python3 generar.py todos --semilla 344430630
python3 conforme.py todos
python3 hostil.py todos
python3 corrientes.py
```

Después ejecuta `velopdf-arena` sobre cualquiera de los PDFs generados en `./out/`.

## Checklist antes de abrir PR

1. Copiar `arena/velopdf.json` a `medir/contrincantes/velopdf.json` en `pdf-arena` (actualizando `autor` y `repo`).
2. Añadir la receta de compilación en `compilar()` de `medir/arena.py` y la descripción en `TEXTO_LECTORES`.
3. Verificar que el motor no reconoce PDFs ni semillas concretas y mantiene `#![forbid(unsafe_code)]`.
4. Confirmar que el código está bajo licencia MIT (`LICENSE`).
