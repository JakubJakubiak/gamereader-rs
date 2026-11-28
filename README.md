# gamereader-rs — prototyp

Prototyp w Ruście: **czyta tekst z ekranu gry i mówi go na żywo** (OCR → TTS) oraz mierzy opóźnienie.
Cel: sprawdzić, czy synteza na żywo ma sens, czy trzeba mieć wcześniej nagrane pliki jak w [GameReader](https://gamereader.pl/biblioteka).
Ma też **tryb zgodności ze starymi bibliotekami GameReadera** (plik dialogów + `output1 (N).ogg`).

## Zasady projektu

- **Wielowątkowość i optymalizacja zawsze** (polecenie z 2026-11-28): nic nie blokuje gry ani pętli
  głosu, każdy wolny etap ma własny wątek, a pracę wykonuje się tylko wtedy, gdy trzeba (diff klatek zamiast stałego OCR).
- Mierzymy przed i po każdej optymalizacji (`bench`, podsumowanie `watch`), zamiast zgadywać.

## Jak działa

Potok wątków (`src/pipeline.rs`):

```
[wątek zrzutu]  co 50 ms zrzut + miniatura (co 2. piksel, średnia bloków) → zmiana?
      ▼  slot "najnowsza klatka" (nowsza zastępuje nieprzetworzoną starszą)
[wątek OCR]     silnik OCR żyje tylko w tym wątku
      ▼  kanał mpsc
[wątek główny]  logika tekstu, biblioteka, głos, pętla systemowa (callbacki mowy na macOS)
[wątki API]     OpenAI / ElevenLabs / Piper: strumień audio, przerywany przy nowej kwestii
```

Przepływ danych:

```
zrzut obszaru (xcap) ──► diff klatki (miniatura 96px; brak zmian = brak OCR)
   └─► OCR systemowy (macOS Vision / Windows.Media.Ocr) ──► sklejenie linii, usunięcie "Imię:"
         └─► [biblioteka?] dopasowanie rozmyte (rapidfuzz, jak w starym GR) ──► odtwórz output1 (N).ogg
         └─► inaczej / brak dopasowania ──► TTS na żywo (system / piper / openai / elevenlabs)
```

- OCR: silniki systemowe, darmowe, bez modeli do pobierania. Vision obsługuje `pl-PL`.
  Windows wymaga pakietu OCR dla polskiego (Ustawienia → Język → dodaj polski; albo
  `Add-WindowsCapability -Online -Name "Language.OCR~~~pl-PL~0.0.1.0"`).
- Każda nowa kwestia **przerywa** poprzednią (jak w grze, gdy ktoś klika dalej).
- `--stable 2` = czekaj na 2 identyczne odczyty (napisy pisane literka po literce).

## Wyniki (MacBook, Apple Silicon, 2026-11-28)

| Etap | Czas |
|---|---|
| OCR linii dialogu (Vision, accurate) | **30–55 ms** na spokojnej maszynie; 70–140 ms przy load 17 + Low Power Mode |
| OCR `--fast` | ~9–35 ms, ale **gubi polskie znaki** (ę→¢, ł→l) — nie nadaje się do PL |
| Pierwsze wywołanie OCR | jednorazowo do kilku s (ładowanie modelu), potem ~100–300 ms → robimy rozgrzewkę na starcie |
| Głos systemowy (Zosia) → start mowy | **1–12 ms** (zdarzenie startu z systemu; synteza >10× szybsza niż czas mowy) |
| Plik z biblioteki → start | < 5 ms |
| Pętla `watch` (replay obrazów), tekst → głos | **60–130 ms** (+ średnio ~50 ms czekania na kolejny zrzut przy interwale 100 ms) |
| Zrzut obszaru 920×170 pt (1840×340 px Retina) | **13–26 ms** |
| **Żywy ekran (Chrome + `fake_game.html`), `watch`** | **59–79 ms, mediana 65 ms** od klatki do głosu (+ ~50 ms na interwał) |
| **Potok wątków (interwał 50 ms), żywy ekran** | **52–74 ms, mediana 71 ms**, +~25 ms czekania na zrzut; ~18 kl./s, **~7,5% jednego rdzenia** |
| Zrzut `--capture cpu` (CGWindowList) | 13–20 ms na klatkę, ~18 klatek/s także gdy nic się nie zmienia |
| Zrzut `--capture gpu` (ScreenCaptureKit / DXGI) | **~1,5 ms** od zmiany do klatki; gdy ekran stoi, **zero klatek** (7 vs 243 w 12 s) |
| Całość `gpu` vs `cpu` (żywy ekran) | 53–88 ms vs 66–122 ms; OCR bywa wolniejszy po bezczynności (CPU zwalnia zegar) |
| `--window` (okno zasłonięte innym oknem) | działa; zrzut okna 15–30 ms, razem 88–92 ms |
| Zmniejszanie obrazu przed OCR | nie pomaga (Vision ~40–50 ms niezależnie od skali) |
| Napisy literka po literce, `--stable 2` | ~70 ms po dopisaniu ostatniej litery + 1 interwał (100 ms) |

Wniosek wstępny: **lokalny łańcuch OCR + TTS mieści się w ~100–200 ms**, czyli dla człowieka praktycznie
od razu. Wcześniej nagrane pliki nie są potrzebne do szybkości — dają tylko **lepszy głos** (aktor/AI premium).
API (OpenAI/ElevenLabs) dołożą typowo 200–600 ms sieci (nie zmierzone — brak kluczy w env).
Najlepszy model docelowy to hybryda: biblioteka plików, gdy jest dopasowanie, a synteza na żywo jako zapas.

Darmowy Edge „Read Aloud” odpada: Microsoft zabezpieczył endpoint zaciemnionym tokenem (Sec-MS-GEC v2),
a prototyp go nie obchodzi.

## Okno programu (GUI)

![GameReader w trakcie czytania](docs/gui-czytanie.png)

![Wybór, co czytać: ekrany i okna z podglądem](docs/gui-wybor-zrodla.png)

Uruchom bez argumentów (`gamereader-rs` albo dwuklik na `.exe`):

- **Co czytać:** *Wybierz, co czytać…* otwiera okno z podglądem ekranów i okien (jak udostępnianie ekranu w przeglądarce). Dla ekranu program chowa się, robi zrzut i na pełnym ekranie obrysowujesz miejsce z napisami; dla okna zaznaczasz fragment na jego zrzucie albo czytasz całe okno (działa też, gdy jest zasłonięte).
- **Zrzut:** GPU / CPU.
- **Głos:** System / Piper / OpenAI / ElevenLabs, głos, tempo, język.
- **Czytanie:** interwał, stabilność (napisy literka po literce), czułość zmian, usuwanie imion, powiększenie.
- **Biblioteka starego GameReadera:** plik dialogów, folder audio, imiona, wczytanie presetu `.json`.
- **Start / Stop / Powtórz / Przerwij mowę**, podgląd tego, co widzi program, rozpoznany tekst i dziennik z czasami.
- Ustawienia zapisują się same.
- Wygląd: ciemny motyw z akcentem w kolorze klasycznych napisów w grach, Inter + Space Grotesk (osadzone, licencja OFL).
- Zrzuty do README: `GRR_SCREENSHOT=docs GRR_DEMO_IMAGES=testdata/dialog1.png,testdata/dialog2.png GRR_AUTOSTART_WINDOW="Moja gra (demo)" gamereader-rs` (program sam robi zrzut swojego okna i się zamyka).

## Komendy

```bash
cargo build --release
B=./target/release/gamereader-rs

$B monitors                      # monitory i współrzędne
$B windows                       # okna (do --window)
$B pick                          # wybór obszaru myszką → --region x,y,w,h
$B langs                         # języki OCR
$B voices --lang pl              # głosy systemowe
$B ocr --image testdata/dialog2.png --runs 20
$B say "Witaj, wędrowcze." --tts system
$B bench --region 40,40,900,150 --tts system,openai,elevenlabs     # pełny pomiar na ekranie
$B bench --image testdata/dialog2.png --tts system

# gra: czytaj na żywo
$B watch --region 40,40,900,150 --strip-names
# zrzut przez CPU zamiast GPU (domyślnie gpu)
$B watch --region 40,40,900,150 --capture cpu
# samo okno gry (działa też, gdy jest zasłonięte); --region = obszar w oknie
$B watch --window "Nazwa gry" --region 30,30,920,190
# napisy literka po literce
$B watch --region 40,40,900,150 --stable 2
# stary preset GameReadera (obszar + dialogi + audio + imiona)
$B watch --preset moj_preset.json
# biblioteka ręcznie + synteza, gdy brak dopasowania
$B watch --region ... --text-file dialogi.txt --audio-dir audio --names-file imiona.txt
# test offline bez gry (obrazy zmieniane co 3 s)
$B watch --image testdata/dialog1.png,testdata/dialog2.png,testdata/dialog3.png --image-ms 3000 --strip-names
```

Symulator gry do testów na ekranie: otwórz `tools/fake_game.html` w przeglądarce
(`?tw` = tekst pisany literka po literce), ustaw `--region` na ramkę dialogu.

### Backendy TTS

| `--tts` | Koszt | Wymaga |
|---|---|---|
| `system` | darmowy, offline | macOS: lepszy głos Zosia (Enhanced/Premium) w Ustawienia → Dostępność → Treść mówiona; Windows: Paulina / głosy naturalne |
| `piper` | darmowy, offline, neuronowy | binarka `piper` (lub `PIPER_BIN`) + model `.onnx` (`--voice` lub `PIPER_MODEL`), np. `pl_PL-gosia-medium` |
| `openai` | płatny | `OPENAI_API_KEY`; domyślnie `gpt-4o-mini-tts`, strumień PCM |
| `elevenlabs` | płatny | `ELEVENLABS_API_KEY`; domyślnie `eleven_flash_v2_5`, strumień PCM; `--voice` = voice_id |

## Pobieranie i wydania

Gotowe paczki (Windows x64, macOS Apple Silicon) są w zakładce **Releases** repo.
Nowe wydanie: `git tag -a v0.2.0 -m "..." && git push origin v0.2.0` — CI zbuduje obie paczki i sam opublikuje release.
Każdy zwykły push też buduje paczki (`dev-<sha>`) jako artefakty w zakładce Actions.

## Build

- macOS: `cargo build --release` (uprawnienie **Nagrywanie ekranu** dla terminala).
- Windows: `cargo build --release` na Windows (MSVC) albo GitHub Actions (`.github/workflows/build.yml`
  buduje `.exe` i binarkę macOS jako artefakty). Kod Windows przechodzi `cargo check --target x86_64-pc-windows-msvc`.
- TLS: natywny (Schannel / Security.framework) — bez kompilatora C przy cross-checku.

## Zgodność ze starym GameReaderem

- preset JSON: `monitor{top,left,width,height}`, `text_file_path`, `audio_dir`, `names_file_path`,
  `CAPTURE_INTERVAL`, `ENABLE_REMOVE_CHARACTER_NAME`
- pliki audio `output1 (N).ogg|mp3|wav|flac`, N = numer linii od 1
- dopasowanie: `fuzz.ratio` na małych literach, progi 60/80, okno 400 w przód / 30 wstecz, nadpisanie globalne +12

Nie ma jeszcze: drugiego obszaru, filtrów linii centralnych, trybu typewriter z prefiksem, wyciszania gry,
zmiany prędkości, GUI i skrótów klawiszowych.
