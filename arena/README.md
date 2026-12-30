# Integración de Azahar PDF Reader con PDF-Arena

Este directorio contiene la ficha (`azahar.json`) lista para enviar un Pull Request a [`devruso-php-caca/pdf-arena`](https://github.com/devruso-php-caca/pdf-arena).

## Protocolo del adaptador

El binario `azahar-arena` implementa exactamente el protocolo común definido en `medir/adaptadores/comun.h`:

```text
azahar-arena FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]
```

Emite una línea JSON por paso con `flush()` inmediato a `stdout`:

```json
{"paso":"motor","nombre":"Azahar PDF Reader","version":"0.4.1"}
{"paso":"abrir","s":0.002140,"paginas":1}
{"paso":"pagina","n":1,"s":0.008420,"pt":[612.000,792.000],"px":[773,1000]}
```

La escritura del archivo `PREFIJO_pN.ppm` (formato binario `P6`) queda fuera de la medición de tiempo `s`.

## Compilación en la arena

```sh
cargo build --release -p azahar-arena
```

En `medir/arena.py` puedes añadir el paso de compilación instalando desde tu etiqueta/commit fijado:

```sh
cargo install --git https://github.com/fgabriel78/Azahar-PDF-Reader --tag v0.4.1 --bin azahar-arena --locked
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

Después ejecuta `azahar-arena` sobre cualquiera de los PDFs generados en `./out/`.

## Checklist antes de abrir PR

1. Copiar `arena/azahar.json` a `medir/contrincantes/azahar.json` en `pdf-arena`.
2. Añadir la receta de compilación en `compilar()` de `medir/arena.py` y la descripción en `TEXTO_LECTORES`.
3. Verificar que el motor no reconoce PDFs ni semillas concretas y mantiene `#![forbid(unsafe_code)]`.
4. Confirmar que el código está bajo licencia MIT (`LICENSE`).
