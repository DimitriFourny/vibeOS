# W-03a — BCM4345 Wi-Fi: REG_ON, firmware y bring-up

## Resultado

Implementé el empaquetado opcional del firmware n61 y el esqueleto del bring-up BCM4345 condicionado a `wifi=on`. La secuencia de hardware queda bloqueada en REG_ON: las fuentes OrchardLinux fijadas por el brief no contienen el controlador GPIO D2186 ni sus direcciones de registros. Por instrucción del brief, no inferí ni escribí registros PMIC; el controlador deja un TODO explícito y no afirma que el firmware haya arrancado en el teléfono.

No se copiaron archivos fuente de firmware a directorios del repositorio. El empaquetador solo lee los nombres permitidos desde el directorio externo y los incorpora a la imagen generada cuando se da `--brcm-fw`.

## Archivos cambiados

- `kernel/src/drivers/apple/brcmfmac.rs` (nuevo): adaptadores BAR0/backplane y BAR2/TCM con límites comprobados, lectura VFS de firmware/NVRAM, selección por `brcmnvram=` o fallback `-m-` con aviso, BringUp con sleep y límite de tiempo de la biblioteca, logs de chip/shared/console y limpieza de fallo. Incluye ktest con BAR falso y el chip de prueba de `vibe-brcm`.
- `kernel/src/drivers/apple/d2186_gpio.rs` (nuevo): descubrimiento por compatible y pin DT; deja REG_ON como TODO, sin escrituras PMIC porque no se encontró fuente de registros.
- `kernel/src/drivers/apple/mod.rs`: declaraciones de módulos e invocaciones de preparación/init del Wi-Fi.
- `kernel/src/drivers/apple/pcie.rs`: `wifi=on` implica PCIe salvo `pcie=off`, obtiene tamaños BAR y expone control de PERST descrito por DT.
- `kernel/Cargo.toml`: dependencia local `vibe-brcm`.
- `xtask/src/main.rs`, `xtask/src/userland.rs`: opción `--brcm-fw DIR` para build/run/image y empaquetado selectivo en `/lib/firmware/brcm/`.
- `CLAUDE.md`: una línea de documentación del flag.

## Fuente OrchardLinux y REG_ON pendiente

Se revisó el árbol de `OrchardLinux/linux` en el commit `0bbfcca6e9763db7b45dfabdb2d5749b22ccb0dd`, indicado por el material DT local. El árbol consultado no contiene un controlador D2186 PMIC GPIO (solo aparecen otros controladores D2186, como ADC y batería); por ello no hay archivo/licencia del driver GPIO que citar ni base para implementar set/clear/readback. El DTS sí identifica `apple,d2186-pmic-gpio`, GPIO 10 para WLAN y `off-on-delay-us = <100000>`. REG_ON debe completarse al localizar una fuente fiable de registros; hasta entonces `wifi=on` registra el TODO y se detiene antes de PCIe.

## Verificación

Todas las compilaciones y pruebas se ejecutaron mediante el wrapper WSL del brief.

- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat`: **exit 0** (dev; `w03a-debug2.log`).
- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat --release`: **exit 0** (`w03a-release.log`).
- Kernel con `--features selftest`: **exit 0** (`w03a-selftest-build.log`); compila el ktest del adaptador fake.
- `cargo test -p vibe-brcm`: **22 passed, 0 failed** (`w03a-brcm-test.log`).
- `VIBE_BRCM_FW_DIR=/mnt/g/Dev/Projects/vibeOS/firmware/n61/lib/firmware/brcm cargo test -p vibe-brcm`: **22 passed, 0 failed** (`w03a-brcm-fw-test.log`); se ejercitó lectura de NVRAM externa.
- `cargo xtask build --release --brcm-fw /mnt/g/Dev/Projects/vibeOS/firmware/n61/lib/firmware/brcm`: **exit 0** (`w03a-fw-build2.log`). Se inspeccionó `target/vibeos/release/system.img`: están los `.bin`, `.clm_blob`, `.txcap_blob` y los NVRAM `...-CORO-m-3.10.txt` y `...-CORO-u-3.7.txt`.
- `cargo xtask build --release` sin flag: **exit 0** (`w03a-nofw-build.log`). Se comprobó que esos nombres no aparecen en la imagen resultante.
- `cargo xtask test --tcg --timeout 900`, ejecutado **una sola vez**: **falló** (`w03a-qemu.log`). QEMU inició con Wi-Fi apagado; al comenzar los 193 tests, `test::time::timers_fire_in_order` hizo panic con `cancelled timer fired` a los 0.54 s. No se reintentó. La suite completa no quedó validada.
- `git diff --check`: sin errores. No se hizo commit.

## Prueba en teléfono

Cuando REG_ON esté implementado a partir de una fuente fiable, iniciar con estos argumentos (la ruta indicada es el nombre dentro del VFS):

```text
wifi=on brcmnvram=brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.10.txt
```

`wifi=on` implica PCIe; no agregar `pcie=off`. Para demostrar el hito en consola serial, recoger exactamente estas etapas del log:

1. REG_ON y espera DT: `brcmfmac: REG_ON=1; regulator settle delay 100 ms complete`.
2. Link PCIe entrenado: línea `apple-pcie: ... link_up=true`.
3. Dispositivo y BAR: `apple-pcie: enumerated Wi-Fi 14e4:43ab ... BAR0=... BAR2=...`.
4. Chip, memoria y archivos leídos: `brcmfmac: chip id=0x4345 rev=... RAM base=... size=... fw bytes=... nvram bytes=...`.
5. Avance de BringUp: logs de polling con intervalo y posterior dirección del área shared.
6. Shared parseada: `brcmfmac: shared @... version=...`.
7. Texto de consola del firmware durante la ventana de 10 s: una o más líneas `brcmfmac fw: ...`.

Con el código actual, el resultado esperado para ese argumento es el TODO de GPIO y la detención segura antes de PCIe; esos logs de éxito anteriores todavía no pueden producirse. No usar `pcie=on` como prueba de Wi-Fi funcionando: solo permite diagnosticar PCIe sin confirmar alimentación REG_ON.

## Cierre del sprint

No apareció un aprendizaje reutilizable que justifique cambiar skills o herramientas; este reporte conserva la limitación y la evidencia. El siguiente ajuste útil es localizar/documentar el controlador D2186 GPIO original o una fuente primaria de sus registros y luego completar la secuencia REG_ON/readback.
