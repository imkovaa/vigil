# vigil

Une plateforme d'observabilité complète dans un seul binaire, écrite en Rust sans
aucune dépendance. Elle regroupe une base de séries temporelles compressée, un
sous-ensemble de PromQL, la recherche dans les journaux, les alertes et une interface
web.

```sh
cargo build --release
./target/release/vigil --demo            # puis http://127.0.0.1:9900
```

Le mode `--demo` simule trois services (`api`, `checkout`, `search`) avec une heure
d'historique. Toutes les 3 à 5 minutes, un incident touche l'un d'eux : erreurs,
lenteur ou file bloquée. Les alertes se déclenchent puis se résolvent d'elles-mêmes.

## Ce qu'il fait

| | |
|---|---|
| **Métriques** | réception au format texte de Prometheus (`POST /api/v1/push`) ou collecte d'autres services (`--scrape job=http://hôte:port/metrics`) |
| **Stockage** | compression Gorilla, environ 2,3 octets par échantillon contre 16 bruts ; journal d'écriture (WAL) avec CRC et instantanés atomiques ; rétention réglable |
| **Requêtes** | sous-ensemble de PromQL, compatible avec l'API HTTP de Prometheus (`/api/v1/query`, `/query_range`, `/series`, `/labels`) |
| **Journaux** | logfmt ou texte libre, index inversé des mots et des étiquettes, histogramme du volume par niveau |
| **Alertes** | règles PromQL avec `for:`, états `pending` puis `firing` puis `resolved`, série `ALERTS`, webhook JSON |
| **Interface** | tableau de bord, explorateur de requêtes, journaux, alertes, état ; graphiques dessinés à la main sur canvas |

vigil se surveille lui-même : il collecte ses propres métriques (`job="vigil"`) et
compte les lignes de journal reçues dans `vigil_log_lines_total`. Une alerte peut donc
porter sur les journaux, par exemple
`rate(vigil_log_lines_total{level="error"}[1m]) > 0.5`.

## PromQL pris en charge

- **Sélecteurs** : `metric{a="x", b!="y", c=~"re", d!~"re"}`, avec `[5m]` et `offset 1h`.
- **Opérateurs** : `+ - * / % ^`, comparaisons (avec ou sans `bool`), `and or unless`,
  correspondance `on(...)` et `ignoring(...)`.
- **Agrégations** : `sum avg min max count stddev topk bottomk quantile`, avec `by` ou `without`.
- **Fonctions** :
  - fenêtres : `rate increase delta irate idelta`, `*_over_time` (avg, sum, min, max, count, last, stddev) ;
  - histogrammes : `histogram_quantile` ;
  - calcul : `abs ceil floor round sqrt exp ln log2 log10 clamp clamp_min clamp_max` ;
  - divers : `time vector scalar absent sort sort_desc`.

`rate` et `increase` gèrent les redémarrages de compteur et l'extrapolation aux bords
de la fenêtre comme Prometheus.

**Non pris en charge** : sous-requêtes, `group_left` / `group_right`, `label_replace`.
Les expressions régulières (`=~`) utilisent un moteur maison sans retour arrière : le
temps d'évaluation reste linéaire, quel que soit le motif.

## Envoyer des données

```sh
# Métriques (l'horodatage en ms est optionnel)
curl --data-binary 'backup_duration_seconds{db="orders"} 42.5' 'http://127.0.0.1:9900/api/v1/push?job=cron'

# Journaux (une ligne par entrée ; les paramètres deviennent des étiquettes)
curl --data-binary 'level=error msg="card declined" order=42' 'http://127.0.0.1:9900/api/v1/logs?service=billing'

# Requête
curl 'http://127.0.0.1:9900/api/v1/query' --data-urlencode 'query=sum by (service) (rate(http_requests_total[1m]))'
```

Recherche dans les journaux :

```
{service="checkout", level=~"error|warn"} timeout "connection refused" -healthcheck
```

- `{...}` : sélecteurs d'étiquettes.
- Mots : tous doivent apparaître.
- `"..."` : phrase exacte.
- `-mot` : exclusion.

## Règles d'alerte

```text
alert HighErrorRate
  expr: sum by (service) (rate(http_requests_total{status=~"5.."}[1m])) / sum by (service) (rate(http_requests_total[1m])) > 0.05
  for: 20s
  severity: critical
  summary: {service} is failing {value} of its requests
```

- `--rules FICHIER` remplace les règles par défaut.
- `--check-rules FICHIER` valide un fichier sans démarrer le serveur.
- `--webhook URL` reçoit en POST les alertes déclenchées et résolues.

## Fonctionnement

```
push / scrape ─► index inversé ─► séries ─► blocs Gorilla de 120 échantillons
                                     │
                          WAL (chaque lot) + instantané (60 s, rename atomique)

requête ─► parseur Pratt ─► évaluateur (un pas à la fois, données lues une fois par sélecteur)
```

- **Gorilla** : les horodatages sont codés en double différence (1 bit si l'intervalle
  est régulier) et les valeurs en XOR avec la précédente (1 bit si elle est inchangée).
- **Durabilité** : chaque lot est écrit dans le WAL avant de répondre. Au démarrage,
  vigil charge l'instantané, puis rejoue le WAL jusqu'au premier enregistrement abîmé
  et coupe la fin déchirée. Un instantané vide le WAL.
- **Journaux** : tampon circulaire (200 000 lignes par défaut) avec listes de
  correspondances triées, intersectées de la plus courte à la plus longue. Ils sont
  persistés en logfmt, et le fichier est compacté quand il dépasse deux fois la capacité.

## Options

```
--listen ADDR          adresse de l'interface et de l'API   [127.0.0.1:9900]
--data DIR             persister métriques et journaux     [mémoire seule]
--retention DUR        durée de conservation                [24h]
--scrape [JOB=]URL     collecter une cible (répétable)
--scrape-interval DUR  période de collecte                  [5s]
--rules FILE           règles d'alerte
--webhook URL          notification des alertes
--log-capacity N       lignes de journal gardées            [200000]
--demo                 trois services simulés
```

## Tests

```sh
cargo test
```

Les tests couvrent :
- **Stockage** : aller-retour Gorilla (valeurs spéciales, tous les écarts), redémarrage
  par WAL et instantané, fin de WAL déchirée, rétention.
- **Requêtes** : PromQL (rate, redémarrages de compteur, quantiles d'histogramme,
  correspondances, erreurs), moteur d'expressions régulières (pas d'explosion sur `(a*)*c`).
- **Formats** : format d'exposition, logfmt, recherche dans les journaux.
- **Alertes** : machine à états.
- **Bout en bout** : un test lance un vrai serveur HTTP, envoie des données, interroge
  l'API, puis redémarre.

## Licence

MIT
