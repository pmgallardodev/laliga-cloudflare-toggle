# laliga-cloudflare-toggle

> Tus webs usan Cloudflare y se caen cada vez que juega LaLiga? Este script lo arregla automaticamente.

Los ISPs espanoles bloquean IPs de Cloudflare durante los partidos de futbol. Si tu web usa el proxy de Cloudflare (nube naranja), **es inaccesible desde Espana** mientras dura el bloqueo.

Este programa detecta los bloqueos en tiempo real y desactiva el proxy CDN automaticamente. Cuando el partido termina, lo reactiva. Sin intervencion manual.

Es un unico binario estatico en Rust (`laliga-toggle`, ~2 MB) sin dependencias externas: no lanza `curl`, `jq` ni `dig`. Sustituye a la version anterior en Bash con el mismo comportamiento (mismas variables, llamadas a Cloudflare, mensajes de Telegram, lineas de log y ficheros de state).

---

## Como funciona

```
  Cada 5 min
      |
      v
 hayahora.futbol  ---->  Tus IPs bloqueadas?
      |                        |
     NO                       SI
      |                        |
  Todo OK              Quitar proxy CDN
                      (naranja -> gris)
                             |
                     Trafico va directo
                      a tu servidor
                             |
                    Cuando termine el
                    bloqueo, restaurar
                      proxy (-> naranja)
```

1. Consulta la API de [hayahora.futbol](https://hayahora.futbol/) para saber si hay bloqueo activo
2. Resuelve las IPs de **cada dominio** desde varios resolvers y comprueba si alguna esta bloqueada (ver abajo)
3. Si lo esta, desactiva el proxy **de ese dominio** via Cloudflare API (nube naranja -> gris)
4. Cuando el bloqueo de ese dominio termina y sigue libre durante `MIN_CLEAR_MINUTES` (15 por defecto), reactiva su proxy exactamente como estaba

### Deteccion de IPs (por que no basta con un `dig`)

Las IPs anycast compartidas de Cloudflare cambian segun el resolver y la ubicacion. Si el programa corre fuera de Espana, un `dig` a secas puede devolver `188.114.96.2` mientras los usuarios de Movistar o DIGI reciben `188.114.96.5`, que es la que esta bloqueada. Por eso, para cada dominio se reune un **conjunto de IPs candidatas** (solo IPs de Cloudflare, A y AAAA) con la union de las consultas equivalentes a:

- `dig` del sistema (primer `nameserver` de `/etc/resolv.conf`; si no responde, los siguientes)
- `dig @1.1.1.1`, `dig @8.8.8.8` y `dig @9.9.9.9`
- `dig @8.8.8.8 +subnet=<cidr>` con subredes de ISPs espanoles (EDNS Client Subnet): Movistar `80.58.0.0/16`, Vodafone `62.37.0.0/16`, Orange `90.160.0.0/16`, DIGI `79.116.0.0/16`, MasMovil `37.29.0.0/16`

Las hace un resolver propio, todas a la vez y con un limite de 2 s (como `dig +time=2 +tries=1`): las 18 consultas de cada dominio, para todos los dominios, salen mientras se descarga el feed. Una respuesta truncada se repite por TCP.

Solo cuentan IPs dentro de los rangos publicados en [cloudflare.com/ips](https://www.cloudflare.com/ips/) (IPv4 e IPv6), con pertenencia exacta al prefijo: una IP de origen como `108.162.1.2` no es de Cloudflare aunque empiece igual que `108.162.192.0/18`.

Si el apex no da ninguna IP de Cloudflare (apex en gris o sin registro A/AAAA) pero tiene subdominios con proxy, el script toma como candidatas las IPs de esos subdominios: lista los registros con proxy de la zona dentro del dominio (sin comodines, como mucho 10 nombres) y resuelve cada uno con `dig` del sistema (A y AAAA) y `dig @8.8.8.8 +subnet` por ISP (A). Coste: como mucho 7 consultas por nombre y 70 por dominio, y una llamada mas a la API de Cloudflare, solo en ese caso.

Un dominio se considera **bloqueado** si alguna entrada de hayahora.futbol con estado actual `true` tiene una IP que:

| Regla | Condicion |
|---|---|
| `exact` | Esta en el conjunto de candidatas |
| `same24` | Esta en la misma /24 IPv4 que una candidata y dentro de los rangos de Cloudflare |
| `same48` | Esta en la misma /48 IPv6 que una candidata y dentro de los rangos de Cloudflare |

Cloudflare reparte IPs vecinas del mismo bloque, asi que un bloqueo en `.5` significa que tus usuarios pueden estar recibiendo `.5` aunque tu veas `.2`. El log indica que regla ha coincidido:

```
[WARN]   [exact] DIGI bloquea 188.114.96.5 (IP nuestra)
[WARN]   [same24] Movistar bloquea 188.114.97.5 (mismo bloque que nuestra 188.114.97.2)
```

La decision es **por dominio**: solo se desactiva el proxy de los dominios cuyo propio conjunto coincide, y cada dominio se reactiva cuando termina su propio bloqueo.

### Histeresis al rehabilitar (`MIN_CLEAR_MINUTES`)

hayahora.futbol a veces alterna entre ejecuciones las IPs vecinas de un mismo bloque (p.ej. `104.21.13.229` bloqueada en una consulta y no en la siguiente). Sin margen, el proxy entraria en un ciclo de quitar y poner cada pocos minutos. Por eso, cuando un dominio deshabilitado aparece libre, el script anota desde cuando lo esta y solo lo rehabilita cuando lleva `MIN_CLEAR_MINUTES` libre sin interrupcion:

```
[INFO]   Libre desde hace 5m, rehabilitando en 10m (MIN_CLEAR_MINUTES=15).
```

- Si el dominio vuelve a aparecer bloqueado, el contador se reinicia.
- `MIN_CLEAR_MINUTES=0` rehabilita en cuanto el dominio queda libre (comportamiento anterior).
- Si hayahora.futbol esta caida (o responde algo vacio o con otra forma) el contador se reinicia: solo cuentan comprobaciones libres seguidas con el feed sano. Mientras tanto manda el timeout de `MAX_DISABLED_HOURS`.
- En `DRY_RUN` solo se indica lo que haria, sin guardar nada.

## Caracteristicas

- **Deteccion precisa**: solo actua si las IPs de tus dominios concretos (o sus vecinas del mismo bloque de Cloudflare) estan bloqueadas, dominio a dominio
- **Crash-safe**: la intencion se guarda en el state *antes* de cada PATCH y se confirma despues; escritura atomica (temporal unico + mv)
- **Idempotente**: ejecutar multiples veces no causa cambios innecesarios
- **Multi-dominio**: gestiona todos tus dominios de Cloudflare a la vez
- **Notificaciones Telegram**: avisa cuando desactiva y cuando reactiva, sin repetir la alerta mientras el bloqueo sigue. Los mensajes que fallan se reintentan desde una bandeja de salida
- **Sin parpadeo**: espera `MIN_CLEAR_MINUTES` libre antes de reactivar el proxy
- **Lock del kernel**: un `flock` sobre `state/toggle-proxy.lock` impide dos ejecuciones a la vez, tambien entre contenedores que comparten el volumen de state
- **Ligero**: un binario estatico; una comprobacion de 8 dominios tarda ~0,3 s y ~0,1 s de CPU (la version Bash, ~4 s y ~2 s de CPU); el feed se valida y se lee en una sola pasada sin cargarlo entero en memoria
- **Timeout de seguridad**: si hayahora.futbol se cae, restaura el proxy tras 12h maximo
- **Log acotado**: rota el log por tamano (`LOG_MAX_BYTES`)
- **DRY_RUN**: modo prueba para verificar sin tocar nada
- **Docker ready**: imagen `scratch` con solo el binario, para desplegar en Coolify, Railway, etc.

## Quickstart

```bash
git clone https://github.com/victorcavero14/laliga-cloudflare-toggle.git
cd laliga-cloudflare-toggle

cargo build --release            # Rust 1.85 o posterior (https://rustup.rs)
cp target/release/laliga-toggle .

cp .env.example .env
# Editar .env con tu token de Cloudflare y dominios

./laliga-toggle once
```

El binario lee `.env` de su propio directorio (como el script lo leia del suyo) y, por defecto, escribe en `logs/` y `state/` junto a el. Los valores de `.env` tienen prioridad sobre las variables de entorno y se releen en cada comprobacion.

| Orden | Uso |
|---|---|
| `laliga-toggle once` | Una comprobacion (cron, pruebas). Sale con 0, con 1 si falta configuracion y con 143 si recibe TERM/INT |
| `laliga-toggle run` | Bucle: una comprobacion cada `CHECK_INTERVAL` segundos (lo que hacia `entrypoint.sh`; es la orden por defecto) |
| `laliga-toggle healthcheck` | Sale con 0 si el bucle ha tocado `HEARTBEAT_FILE` (`/tmp/heartbeat`) hace menos de 3 intervalos |

## Configuracion

### 1. Token de Cloudflare

1. Ve a [dash.cloudflare.com/profile/api-tokens](https://dash.cloudflare.com/profile/api-tokens)
2. **Create Token** > plantilla **Edit zone DNS**
3. **Zone Resources**: selecciona tus zonas (o todas)
4. Copia el token

### 2. Zone IDs

En el panel de Cloudflare de cada dominio > **Overview** > barra lateral derecha > **Zone ID**

### 3. Variables de entorno (.env)

```bash
# Cloudflare
CLOUDFLARE_API_TOKEN="tu_token"
DOMAINS="zone_id_1:dominio1.com,zone_id_2:dominio2.com"

# Telegram (opcional)
TELEGRAM_BOT_TOKEN="bot_token"
TELEGRAM_CHAT_ID="-123456789"

# Opciones
DRY_RUN=false            # true = solo detecta, no toca nada (ni Cloudflare ni ficheros de state)
CHECK_INTERVAL=300       # segundos entre checks, 10-86400 (solo Docker)
MAX_DISABLED_HOURS=12    # maximo tiempo sin proxy si hayahora.futbol cae, 1-720
MIN_CLEAR_MINUTES=15     # minutos libre seguidos antes de rehabilitar, 0-10080 (0 = al momento)
```

Los numeros se leen en base 10 (`08` son 8) y deben estar en su rango; un valor invalido se avisa con `WARN` y se usa el valor por defecto. Los nombres (`DOMAINS`, `PROTECTED_DOMAINS`, registros) se comparan sin distinguir mayusculas y sin punto final.

El formato de `DOMAINS` es `ZONE_ID:DOMINIO` separados por comas, sin espacios obligatorios (se recortan): `DOMAINS="abc123:example.com,def456:example.org"`. El script gestiona el dominio y todos sus subdominios.

Variables opcionales adicionales:

```bash
PROTECTED_DOMAINS="cdn.example.com"   # nunca se les quita el proxy (separados por comas)
LOG_FILE=logs/toggle-proxy.log        # ruta del log
LOG_MAX_BYTES=5242880                 # rota el log al pasar de este tamano (0 = nunca)
STATE_FILE=state/proxy_disabled.json  # ruta del state file
HAYAHORA_API=https://hayahora.futbol/estado/data.json  # fuente de bloqueos (util para pruebas)
DNS_QUERY_ROUNDS=3                    # veces que se repite cada consulta DNS, 1-5 (1 = como la version Bash)
```

`DNS_QUERY_ROUNDS` repite cada consulta (resolver, tipo y subred ECS) en sockets independientes y une las respuestas. Los resolvers publicos rotan las IPs de Cloudflare entre respuestas, asi que con mas rondas se reunen mas de las IPs que pueden recibir los usuarios y es menos probable que un bloqueo pase desapercibido. Con 3 (por defecto) una comprobacion de 8 dominios sigue tardando menos de un segundo.

## Despliegue

### Cron (VPS / servidor)

```bash
crontab -e
```

```
*/5 * * * * /ruta/a/laliga-cloudflare-toggle/laliga-toggle once >> /ruta/a/laliga-cloudflare-toggle/logs/cron.log 2>&1
```

### Docker / Coolify

```bash
docker build -t laliga-cloudflare-toggle .
docker run -d \
  -e CLOUDFLARE_API_TOKEN="tu_token" \
  -e DOMAINS="zone_id:dominio.com" \
  -e DRY_RUN=true \
  -v laliga-state:/app/state \
  laliga-cloudflare-toggle
```

En **Coolify**: crear recurso Docker, apuntar al repo, configurar variables de entorno desde la UI, y anadir volumen persistente `/app/state`.

Comprobar la imagen antes de desplegarla (el `docker build` ya falla si el binario no es estatico):

```bash
docker build -t laliga-cloudflare-toggle:rust .
docker run --rm laliga-cloudflare-toggle:rust --version
docker image ls laliga-cloudflare-toggle:rust                  # ~2 MB
# Una comprobacion en modo prueba sobre una COPIA del volumen de state
docker run --rm -e DRY_RUN=true -e DOMAINS="zone_id:dominio.com" \
  -v "$PWD/state-copia:/app/state" laliga-cloudflare-toggle:rust once
# El bucle, con margen para parar y su healthcheck
docker run -d --name laliga --stop-timeout 45 --env-file .env \
  -v laliga-state:/app/state laliga-cloudflare-toggle:rust
docker inspect --format '{{.State.Health.Status}}' laliga       # healthy a los ~60 s
docker stop laliga && docker logs laliga | tail -3              # "Senal TERM: saliendo."
```

Si el compose de Coolify define su propio `healthcheck` o `command` con `sh`, `stat` o `./entrypoint.sh`, hay que quitarlo: la imagen no tiene shell y ya trae `HEALTHCHECK ["/app/laliga-toggle", "healthcheck"]`.

> **Importante**: el volumen `/app/state` debe persistir entre redeploys para que el script sepa que registros desactivo.

La imagen es `scratch` con el binario en `/app/laliga-toggle`, los directorios `/app/logs` y `/app/state` y `/tmp` para el latido. No lleva shell: el `HEALTHCHECK` es `laliga-toggle healthcheck`. Tampoco necesita certificados del sistema (lleva los de Mozilla dentro). Las rutas, las variables y el formato de los ficheros de `state/` no cambian, asi que se puede desplegar sobre el volumen de la version Bash sin que nada se active o desactive por el cambio.

`docker stop` envia TERM al bucle: la peticion en curso termina (una llamada a Cloudflare puede tardar hasta 30 s), la comprobacion se detiene en el siguiente paso, libera el lock y el proceso sale con 0. Conviene dar margen: `docker stop -t 45` (o `stop_grace_period: 45s` en Compose). Si aun asi se corta un PATCH, queda `pending` y la siguiente ejecucion lo reconcilia.

## Que registros DNS modifica

| Criterio | Valor |
|---|---|
| Tipos | A, AAAA, CNAME |
| Scope | Dominio configurado + todos sus subdominios |
| Condicion | `proxiable: true` y actualmente `proxied: true` |
| Cambio | Solo el campo `proxied` (`{"proxied": false}` / `{"proxied": true}`): nunca nombre, contenido ni TTL |
| Paginacion | Se leen todas las paginas de `dns_records` (`result_info.total_pages`, maximo 50) |
| Registros manuales en gris | Nunca se tocan |
| Registros de solo lectura (`meta.read_only`, p.ej. creados por un Worker) | Se saltan: Cloudflare no permite editarlos (error 1043) |

## Seguridad ante fallos

| Escenario | Comportamiento |
|---|---|
| Crash, timeout o fallo de log en mitad de un PATCH | Antes de cada PATCH el registro se guarda en el state como `pending`. La siguiente ejecucion lo comprueba con un GET: en gris se confirma (y se alerta); con proxy se descarta y, si sigue bloqueado, se vuelve a quitar; si ya no existe se descarta |
| Cloudflare rechaza un PATCH (4xx) | El registro no cambio: se retira del state y se registra el `errors` de la API |
| Crash mid-enable | Registros rehabilitados se borran del state uno a uno. Siguiente ejecucion retoma los pendientes |
| Restauracion parcial | Cada registro restaurado se cuenta y se alerta aunque otros del dominio fallen; la alerta indica cuantos siguen en gris |
| Registro eliminado en Cloudflare (404 / 81044) | Se da por resuelto, con una linea de log |
| Ejecucion concurrente | `flock` exclusivo sobre `state/toggle-proxy.lock` (el kernel lo libera si el proceso muere; vale entre contenedores del mismo host que comparten el volumen, p.ej. durante un despliegue). Ademas se toma el lock de la version Bash, `state/toggle-proxy.lock.d` (con `mkdir` y PID dentro), para que un contenedor Bash antiguo espere; uno que haya dejado la version Bash se respeta hasta que tiene mas de 30 minutos (su PID puede ser de otro contenedor) |
| `.env` con sintaxis no admitida o `DRY_RUN` distinto de `true`/`false` | `ERROR` y salida con 1 sin tocar nada. Se admiten `$VAR`, `${VAR}` y `${VAR:-x}`, `${VAR-x}`, `${VAR:=x}`, `${VAR=x}`, `${VAR:+x}`, `${VAR+x}` como en Bash; `$(...)`, comillas invertidas, otros `${...}` u ordenes no |
| hayahora.futbol caido, HTTP de error, cuerpo vacio o con otra forma | Cuenta como feed no disponible: no toca nada (fail-safe), reinicia el contador de libre y, si el proxy lleva mas de `MAX_DISABLED_HOURS` desactivado, lo restaura por timeout |
| `disabled_at` ISO antiguo (`...Z`) | Se interpreta siempre como UTC, sin depender de `date` (GNU, BusyBox o BSD). Uno ilegible se registra como `ERROR` y se da por vencido: nunca espera para siempre |
| State de una version anterior | Los registros sin campo `domain` se asignan por nombre; un archivo de IPs antiguo (lista) se aplica a todos los dominios; sin archivo de IPs se usa el check amplio de Cloudflare |
| State u otro fichero JSON corrupto | Se mueve a `<fichero>.corrupt-<epoch>`, se registra como `ERROR` y se alerta por Telegram. Nunca se trata como vacio. Si era el state, el script ya no sabe que registros quito y **no los restaura solo**: revisa en Cloudflare los registros en gris de los dominios que indica la alerta y borra el `.corrupt` al terminar. Mientras exista, no se borran los ficheros de IPs ni de marcas de libre. Un fichero de IPs o de marcas corrupto no impide seguir restaurando el state |
| El log no se puede escribir (disco lleno, permisos) | No aborta la ejecucion: el state y las alertas siguen |
| Telegram rechaza un mensaje | `429`, `5xx` o error de red: va a la bandeja de salida y se reintenta al empezar la siguiente ejecucion respetando `retry_after`. Otros `4xx`: `ERROR` con la `description` y se descarta |
| hayahora.futbol alterna IPs vecinas | Histeresis: no rehabilita hasta `MIN_CLEAR_MINUTES` libre seguido |
| `docker stop` | La peticion en curso termina, la comprobacion se detiene, libera el lock y el proceso sale con 0 |

## Estructura

```
laliga-cloudflare-toggle/
├── src/
│   ├── main.rs          # Ordenes run, once y healthcheck
│   ├── run.rs           # Una comprobacion: lock, feed, decision por dominio, Cloudflare, alertas
│   ├── entrypoint.rs    # Bucle, senales TERM/INT, latido y healthcheck
│   ├── ipmatch.rs       # Funciones puras (rangos de Cloudflare, /24, /48, textos, fechas, numeros)
│   ├── feed.rs          # Validacion y lectura en streaming del feed de hayahora
│   ├── dns.rs           # Resolver DNS minimo (EDNS Client Subnet, consultas en paralelo)
│   ├── http.rs          # Cliente HTTPS (ureq + rustls)
│   ├── state.rs         # Ficheros de state, escritura atomica
│   ├── env.rs           # Entorno y .env
│   └── log.rs           # Log y rotacion
├── tests/
│   ├── run-all.sh               # fmt, clippy, cargo test, integracion, bucle y paridad
│   ├── test-integration.sh      # Escenarios completos contra Cloudflare/Telegram/feed/DNS falsos
│   ├── test-entrypoint.sh       # Senales, CHECK_INTERVAL, latido y healthcheck del bucle
│   ├── parity.sh                # Compara cada escenario con la version Bash anterior
│   └── integration/
│       ├── mock_server.py       # HTTP y DNS falsos para el binario (responde con los stubs)
│       └── bin/                 # Stubs de curl, dig y date (nunca salen a la red)
├── benches/compare.sh   # Bash frente a Rust en una comprobacion real (DRY_RUN)
├── Cargo.toml
├── Dockerfile           # Build musl estatico + imagen scratch
├── .env.example         # Plantilla de configuracion
├── state/               # State files (persisten entre ejecuciones)
│   ├── proxy_disabled.json      # Registros desactivados por el script
│   ├── proxy_disabled_ips.json  # IPs de Cloudflare guardadas por dominio: {"dominio": ["ip", ...]}
│   ├── proxy_disabled_clear.json  # Desde cuando esta libre cada dominio: {"dominio": epoch}
│   ├── proxy_disabled_outbox.json # Notificaciones de Telegram pendientes de reenviar (max 20)
│   ├── toggle-proxy.lock.d/       # Lock de ejecucion (con el PID dentro)
│   └── *.corrupt-<epoch>          # Ficheros corruptos en cuarentena

└── logs/                # Logs de ejecucion
    ├── toggle-proxy.log
    └── toggle-proxy.log.1, .2   # Rotados por tamano (LOG_MAX_BYTES)
```

## Tests

```bash
bash tests/run-all.sh                  # todo: fmt, clippy, cargo test, integracion, bucle y paridad
cargo test                             # unitarios (los de lib/ip-match.sh, portados uno a uno)
cargo build --release && bash tests/test-integration.sh lock   # escenarios cuyo nombre contiene "lock"
bash tests/parity.sh                   # mismos escenarios con la version Bash (del historial de git) y diff
bash benches/compare.sh                # Bash frente a Rust en una comprobacion real en DRY_RUN
```

Los tests de integracion ejecutan el binario en un directorio temporal contra `tests/integration/mock_server.py`, que hace de Cloudflare, Telegram, hayahora y DNS respondiendo con los mismos stubs que usaba la version Bash (`tests/integration/bin`): nunca llaman a Cloudflare ni a Telegram. Para ello el binario acepta, solo en tests, `TOGGLE_TEST_CF_API_BASE`, `TOGGLE_TEST_TELEGRAM_API_BASE`, `TOGGLE_TEST_DNS_SERVER` y `TOGGLE_TEST_NOW_FILE`; sin ellas usa los valores de produccion. Cubren feed invalido, CIDR, numeros con ceros, fechas legacy en otra zona horaria, nombres en mayusculas, renombrados, PATCH incierto, state corrupto, paginacion, caidas del feed, restauraciones parciales, apex en gris, avisos de mitigacion parcial, bandeja de Telegram, lock, rotacion del log y senales.

`tests/parity.sh` ejecuta cada escenario con las dos implementaciones y compara, ejecucion a ejecucion, el log (sin la hora), las llamadas HTTP, los mensajes de Telegram, los ficheros de state y los registros resultantes.

## Notificaciones Telegram

Configura `TELEGRAM_BOT_TOKEN` y `TELEGRAM_CHAT_ID` para recibir alertas:

**Cuando desactiva el proxy:**
> 🔴 **Proxy Cloudflare DESHABILITADO**
>
> LaLiga ha activado bloqueos. Se ha quitado el proxy en 2 registro(s) nuevo(s), 12 en total:
> - A example.com -> 1.2.3.4
> - A www.example.com -> 1.2.3.4
>
> Motivo:
> example.com: 5 coincidencias: DIGI 188.114.96.5 (same24), Movistar 188.114.97.5 (exact), Orange 188.114.96.7 (same24) +2 mas

Si la mitigacion es parcial, la alerta anade un bloque **Mitigacion parcial**: un CNAME con proxy que apunta fuera del dominio (si el destino tiene proxy, el trafico sigue pasando por Cloudflare) o un registro de solo lectura con proxy en ese nombre.

La alerta solo lista los registros deshabilitados en esa ejecucion: mientras el bloqueo sigue no se repite. El motivo se resume por dominio (total de coincidencias, las 3 primeras y "+N mas").

**Cuando lo reactiva:**
> 🟢 **Proxy Cloudflare REHABILITADO**
>
> El bloqueo ha terminado. Se ha restaurado el proxy en 12 registro(s).

Si solo se pudo restaurar una parte, la alerta lista lo restaurado y cuantos registros siguen en gris por dominio. Si un fichero de state esta corrupto llega una alerta ⚠️ con el fichero en cuarentena y los dominios a revisar.

Las listas largas se recortan (con "… (truncado)") para no pasar del limite de 4096 caracteres de Telegram. Si Telegram rechaza un mensaje, el log muestra `ERROR` con su `description`; los rechazos temporales (`429`, `5xx`, red) se guardan en `state/proxy_disabled_outbox.json` y se reenvian en la siguiente ejecucion.

## FAQ

### Solo afecta a webs en Espana?

El bloqueo lo hacen los ISPs espanoles (Movistar, Orange, Vodafone, DIGI, MasMovil). Usuarios de otros paises no se ven afectados. Al quitar el proxy CDN temporalmente, tus usuarios espanoles pueden acceder pero pierden la cache de Cloudflare durante el partido (~2-3h).

### Se pierde la cache de Cloudflare?

Si, durante el bloqueo el trafico va directo a tu servidor. Cuando el proxy se reactiva, la cache se reconstruye progresivamente.

### Que pasa si tengo registros que quiero mantener en gris?

El script solo desactiva registros que estan en naranja (proxied). Los que ya estan en gris nunca se tocan. Al rehabilitar, solo reactiva los que el mismo desactivo.

### Como se si mis IPs estan bloqueadas ahora?

Visita [hayahora.futbol](https://hayahora.futbol/) o ejecuta el script con `DRY_RUN=true`.

### Necesito dar de alta algo en hayahora.futbol?

No. La API es publica y gratuita. El script solo consulta `https://hayahora.futbol/estado/data.json`.

## Creditos

- [hayahora.futbol](https://hayahora.futbol/) - API de deteccion de bloqueos de LaLiga
- [Cloudflare API v4](https://developers.cloudflare.com/api/) - Gestion de DNS

## Licencia

MIT
