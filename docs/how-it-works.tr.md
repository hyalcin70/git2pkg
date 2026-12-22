Diller: [English](how-it-works.md) · [Deutsch](how-it-works.de.md) · **Türkçe** · [Español](how-it-works.es.md) · [Français](how-it-works.fr.md)

# git2pkg nasıl çalışır

`git2pkg`, herkese açık bir Git deposundan yerel bir Linux paketi
(`.pkg.tar.zst`, `.deb`, `.rpm`) veya tek bir program üretir. Derlemenin tamamı
tek kullanımlık bir konteynerde çalışır; ana sistemin ne derleyiciye ne de
derleme kütüphanelerine ihtiyacı vardır. Tüm kararlar sabit kurallara dayanır:
dosya tespiti, derleyici çıktısı üzerinde düzenli ifadeler ve konteynerdeki
paket yöneticisi. Yapay zekâ, LLM çağrısı veya harici servis yoktur.

Desteklenen projeler CMake, Meson, Autotools, Cargo, Go, Python, Make veya
qmake kullanan yerel Linux masaüstü ve CLI uygulamalarıdır. Gömülü/mikrodenetleyici
araç zincirleri, IDE eklentileri, mobil uygulamalar ve web uygulamaları kapsam
dışıdır. Herkese açık bir depo tek başına Linux desteği anlamına gelmez: projenin
kendi resmî açıklaması belirleyicidir.

## Derleme adım adım

1. **Kaynağı al.** Depo kalıcı önbelleğe (`~/.cache/git2pkg/repos/repo-<hash>`)
   klonlanır ve orada güncellenir. Güncelleme hataya kapalıdır: başarısız bir
   fetch, reset veya clean derlemeyi durdurur; `git fsck` ve temiz bir
   `git status` zorunludur ve çalışma alanı doğrulanmış commit ile eşleşmelidir.
   İstenen ref, onun için alınan commit ile karşılaştırılır. `--require-signature`
   ile Git, etiketi veya commit'i GPG anahtarlığınızdaki bir anahtarla
   doğrulamalıdır. `--isolated-source` ile doğrulanmış commit `git archive` ile
   açılır; ağaçta `.git`, kanca veya yerel Git yapılandırması bulunmaz. Paket
   sürümü, açmadan önce doğrulanmış önbellekten çözülür; böylece izole bir
   derleme etiketten türetilen sürümü korur. Derleme sırasında `git describe`
   çağıran projeler normal modu gerektirir. Derleme, `builds/build-<id>/src`
   altındaki bağımsız bir kopya üzerinde çalışır.
2. **Profil çıkar.** Bir tarayıcı ana izi (derleme sistemi) ve yanındaki yan
   izleri kaydeder: `src-ui/` ya da `frontend/` altındaki web arayüzü, bir belge
   üreticisi, systemd birimleri veya kabuk tamamlamaları. Sonuç günlüğe yazılır:
   `[profile] primary=python, side_tracks=[web-frontend:pnpm]`.
3. **Konteyneri başlat.** Podman (tercih edilir) veya Docker, hedef dağıtımın
   imajını çalıştırır: `debian:13`, `fedora:45` veya `opensuse/tumbleweed` gibi.
   İmaj iş bitince atılır.
4. **Hazırla.** Proje kopyalanır, derleme sisteminin araçları kurulur, daha önce
   öğrenilen paketler önceden yüklenir.
5. **Derle.** Üretilen adım yapılandırır ve derler. Başarısız olursa kendi
   kendini onarma başlar.
6. **Sahnele.** Projenin kurulum kuralları bir sahneleme dizinine yazar; yoksa
   derlenen programlar ve kütüphaneler genel olarak yerleştirilir.
7. **Paketle.** Sahneleme ağacı, meta veriler ve çalışma zamanı bağımlılıklarıyla
   birlikte hedef biçime dönüşür.
8. **Doğrula.** İçerik ve çalışabilirlik denetlenir – masaüstü girdisi olan bir
   paket, o girdide adı geçen programı içermelidir.
9. **Temizle.** Çalışma kopyası ve derleme önbelleği silinir; kaynak önbelleği
   açıkça silinmediği sürece kalır.

## Ana iz ve yan izler

`git2pkg` bulduğu ilk derleme sisteminde durmaz. Bir ana izi ve tüm yan izleri
günlüğe yazar:

- **web-frontend**: `package.json` içeren `src-ui/` veya `frontend/`; paket
  yöneticisi `pnpm-lock.yaml`, `yarn.lock` ya da `packageManager` alanından
  gelir.
- **docs**: Sphinx (`docs/conf.py`), MkDocs (`mkdocs.yml`) veya Docusaurus.
- **systemd-units** ve **shell-completions**: standart `packaging/`
  dizinlerinden.

Öğrenilen tarifler hem birleşik anahtar altında (örneğin
`tracks:python+web-frontend:pnpm:arch`) hem de yalın ana iz altında saklanır.
Aynı bileşime sahip yeni bir proje deneyimi doğrudan devralır; farklı yan izleri
olan proje ana ize geri düşer.

## Derleme seçenekleri ve ön denetim

URL gönderildikten sonra arayüz proje bildirimlerini okur ve derleme başlamadan
önce bir derleme seçenekleri penceresi açar. Algılama seçilecek bir şey
bulamazsa (bildirilen seçenek yok, Python ön yüz anahtarı yok ve elle
CMake/Meson alanı yok), pencere atlanır ve derleme doğrudan başlar:

- `Cargo.toml` içindeki `[features]` bölümünden **Cargo özellikleri**.
- `CMakeLists.txt` içindeki `option(...)` girdilerinden **CMake seçenekleri**.
- `meson.options` veya `meson_options.txt` dosyasından **Meson seçenekleri**
  (mantıksal, açılır liste ve metin seçenekleri).

Projenin varsayılanları seçili kalır. Yalnızca varsayılandan farklı değerler
aktarılır: Cargo `--features` alır (bir varsayılan özelliğin işareti
kaldırıldıysa ayrıca `--no-default-features`), CMake ve Meson `-DKEY=VALUE`
alır. Yalnızca Cargo kullanan projelerde sadece özellik onay kutuları görünür.
`src-ui/package.json` veya `frontend/package.json` içeren Python projelerinde
doğrudan bir "Python ön yüzünü atla" anahtarı bulunur. Elle CMake/Meson girişi
bir bağlantının arkasında gizlidir ve yalnızca proje `-D` tanımlarını
kullanabiliyorsa gösterilir.

Pencere önbellekteki klondan açılır. **Yenile** klonu yalnızca istendiğinde
günceller, bildirimleri yeniden okur ve hâlâ var olan seçeneklerdeki seçimleri
korur. Hedef imaj asla değiştirilmez ve ek bir depo karıştırılmaz.

**Ön denetim** (`--preflight` veya arayüzdeki "Gereksinimleri denetle") CMake,
Meson, Cargo, `pyproject.toml` ve bir ön yüz `package.json` dosyasındaki
bildirilen asgari sürümleri okur, ardından hedef konteyneri yoklar. Her
gereksinimi kaynak dosyasıyla birlikte bildirir ve şu kodla çıkar:

```text
0  bildirilen tüm gereksinimler karşılandı
3  bildirilen bir gereksinim karşılanmadı
2  ön denetimin kendisi başarısız oldu
```

Rapor bilgilendiricidir. Çok eski bir Rust araç zinciri derleme sırasında
Rustup ile yine de onarılabilir; ön denetim onarım sonrası durumu değil, hedef
imajın temel araç zincirini bildirir.

## Bağımlılık çözümü

Eksik başlıklar, pkg-config modülleri, CMake modülleri, araçlar ve bağlayıcı
kütüphaneleri derleyici çıktısından okunur. `git2pkg` konteynerde uygun dağıtım
paketini arar, kurar ve eksik eserin gerçekten var olduğunu doğrular:

- Bir paket yalnızca eseri gerçekten sağlıyorsa öğrenilir (başlık, modül,
  program, kütüphane, CMake yapılandırması).
- Sağlayıcıyı yalnızca çeken bir paket çözüm sayılmaz; gerçek sahibi belirlenir.
- Var olmayan veya sürekli başarısız olan adaylar olumsuz önbelleğe alınır ve
  iki denemeden sonra engellenir.
- Python bağımlılıkları (`[project].dependencies`) bir tablo ve adlandırma
  kuralıyla dağıtım paketlerine eşlenir; meta verilerden önce depoların bunları
  sunduğu denetlenir. Bulunmayanlar çıkarılır ve günlüğe yazılır, asla katı
  bağımlılık olarak yazılmaz.

Python projeleri bir kez tekerlek (wheel) olarak derlenir ve bu tekerlek kurulur
– ikinci bir kaynak derlemesi yoktur. Web arayüzü önceden npm, pnpm veya yarn
ile üretim modunda derlenir, kaynak haritaları atılır ve dosyalar birincil
Python web uygulaması paketinde `static/frontend/` (veya
`usr/share/<paket>/frontend/`) altına konur. Paket dizinindeki üst düzey bir
`conftest.py`, iki paket çakışmasın diye kaldırılır.

## Kendi kendini onarma

Derleme, hiçbir paketin çözemeyeceği bir hatayla başarısız olursa `git2pkg`
genel hipotezleri dener – yalnızca konteynerde, asla tahminle:

- **Bildirimsel kurallar** (`assets/healing_rules.json`): eski C bayrakları
  (`-std=gnu17 -fcommon` ve yumuşatılmış tanılar), eski C++ bayrakları,
  `autoreconf -fi`, CMake ilke alt sınırı veya paralellik hatalarında tek iş.
- **Yapı bilgisi**: teknik imza başına doğrulanmış paket ve bayrak
  bileşimleri (dağıtım, derleme sistemi, özellikler, modüller); aynı yapıya
  sahip projeler yeniden kullanır.
- **Tarifler**: başarılı strateji ve paket listesi; depo için birebir, imza ve
  iz bileşimi için genel.
- **Cargo özellikleri**: Hata iletisi `cargo build --features sqlite` (veya
  `--all-features`) diyorsa derleme tam bu bayraklarla bir kez yinelenir ve
  tarife kaydedilir. Normal `cargo build --release` değişmez.
- **Eski Cargo**: `edition2024` için çok eski olan dağıtım Cargo'su bir araç
  zinciri sorunu sayılır ve Rustup üzerinden güncel kararlı Rust ile yeniden
  denenir. Cargo projeleri `cargo`/`rustc` paketlerini başlangıçta kurar.
- **Eski SUSE meta verileri**: temel hazırlık adımı zypper meta verilerini
  yeniler ve Leap 15.6 ile daha yeni sürümlerin sunduğu `pkg-config` yeteneğini
  ister.

Hatayı aşan bir hipotez soyutlanır – yollar, sayılar ve tırnak içindeki adlar
yer tutucuya dönüşür – ve doğrulanmış kural olarak saklanır. Aynı hata sınıfına
sahip sonraki proje onu hemen kullanır.

### Şemalar ve geçiş

Tarifler `recipe_schema_version`, tüm öğrenme durumu `schema_version` taşır.
`git2pkg` güncellenip sürüm değiştiğinde yükleme durumu otomatik geçirir:

```text
[learn] migrated learned state to schema v8 (kept 3 verified rules,
cleared stale recipes/failures)
```

Doğrulanmış araç-paket kuralları ve doğrulanmış onarım kuralları kalır. Derleme
tarifleri, saklanan "strateji başarısız" işaretleri, olumsuz önbellek ve
doğrulanmamış veya açıkça geçersiz girdiler atılır. Güncellemeden sonra elle
sıfırlama gerekmez.

## Paketleme

- **Arch/CachyOS**: `.pkg.tar.zst`, doğrudan `.PKGINFO`/`.MTREE` üzerinden;
  varsa `PKGBUILD` `makepkg` ile kullanılır.
- **Debian/Ubuntu/Mint**: `.deb` `dpkg-deb` ile, bağımlılıklar `dpkg-shlibdeps`
  ile; projenin kendi `debian/` dizini `dpkg-buildpackage` ile kullanılır.
- **Fedora/RHEL ve openSUSE**: `.rpm` `rpmbuild` ile; projenin kendi `*.spec`
  dosyası tercih edilir.
- **Tek dosya**: derlenen program tek bir dosya olarak.

Paket dosya adları hedef imajı içerir, örneğin
`name_1.0_amd64-ubuntu-24.04.deb`,
`name-1.0-1.x86_64-fedora-45.rpm` veya
`name-1.0-1-x86_64-opensuse-leap-16.1.pkg.tar.zst`; böylece farklı sürümlerin
çıktıları birbirinin üzerine yazmaz.

Meta veriler (ad, sürüm, açıklama, lisans, URL) projenin bildirimlerinden veya
Git etiketlerinden gelir. `HEAD` tam olarak bir etikette değilse sürüme anlık
görüntü eki eklenir (`.r<sayı>.g<hash>`).

Çalışma zamanı bağımlılıkları tahmin edilmez, belirlenir: doğrudan bağlanan
kütüphaneler, `hicolor` simgeleri için simge teması, Python paketleri için
Python yorumlayıcısı ve `dlopen` ile yüklenen kütüphaneler (yalnızca öneri
olarak). Python paketleri meta verilerden önce depolara karşı denetlenir.

## Öğrenme ve paylaşma

Öğrenme durumu `~/.config/git2pkg/learned_mappings.json` içindedir ve
doğrulanmış bağımlılık kurallarını, onarım kurallarını, yapı bloklarını,
tarifleri ve olumsuz önbelleği tutar. Her çalıştırmada büyür ve eşzamanlı
yazarlara (arayüz ve CLI) karşı korunur; bozuk bir dosya üzerine yazılmak yerine
saklanır.

Genel kurallar arayüzden veya CLI'den paylaşılabilir:

```bash
git2pkg --export-learning rules.json
git2pkg --import-learning rules.json
```

Dışa aktarım yalnızca genel bilgi içerir – paket tablosu, doğrulanmış onarım
kuralları, yapı blokları – depo karmaları, URL'ler veya yollar olmadan. İçe
aktarım her girdiyi denetler; URL'leri, kabuk sözdizimini ve bilinmeyen
komutları reddeder.

## Önbellekler ve konumlar

- `~/.cache/git2pkg/repos/repo-<hash>`: kalıcı kaynak klonları; her çalıştırmada
  güncellenir, 14 gün kullanılmazsa veya 2 GB / 20 girdi sınırı aşılırsa
  temizlenir.
- `~/.cache/git2pkg/builds/build-<id>`: geçici çalışma kopyaları; 24 saatten eski
  sahipsiz dizinler silinir.
- `~/.config/git2pkg/learned_mappings.json`: öğrenme durumu; önbellek
  temizliğinden hiç etkilenmez.
- Çıktı: varsayılan `~/Downloads/git2pkg`, değiştirilebilir.

Başarılı bir derlemeden sonra arayüz, bu deponun kaynak önbelleğinin saklanıp mı
silineceğini sorar; boyut gösterilir.

## Grafik arayüz

- **Üst çubuk**: motor (Auto/Podman/Docker), dil (EN/DE/TR/ES/FR), tema ve bilgi
  penceresi.
- **Form**: depo URL'si, hedef biçim, hedef sürüm (Debian, Ubuntu, Fedora,
  AlmaLinux/Rocky, openSUSE Leap/Tumbleweed ve Arch için hazır ayarlı serbest
  metin), çıktı klasörü, "Git karması olmadan paket sürümü" seçeneği ve dışa
  aktarma, içe aktarma ve sıfırlama ile öğrenilen kural sayısını içeren bir
  "Araçlar" menüsü vardır.
  **Gereksinimleri denetle** ön denetimi çalıştırır. **Derlemeyi başlat**,
  derleme başlamadan önce derleme seçenekleri penceresini açar.
- **Derleme görünümü**: renkli satırlarla canlı günlük, adım göstergesi ve
  turlar.
- **Başarı penceresi**: paketi kur (otomatik dizin yenilemesi ve yansı
  sorunlarında anlaşılır ipucu ile), çıktı klasörünü aç veya yalnızca kapat.
- **Hata penceresi**: sonraki stratejiyi dene veya depo önbelleğini doğrudan sil.
- **Başlangıç**: hedef biçim ve sürüm oturum durumudur – arayüz her zaman
  algılanan ana makine dağıtımıyla açılır.

## Komut satırı

```text
git2pkg --cli <URL> [--format=package|binary] [--target=auto|arch|debian|ubuntu|
        fedora|opensuse] [--target=<aile>:<etiket>] [--ref=<tag|branch|commit>]
        [--define=KEY=VALUE] [--feature=NAME]
        [--without-frontend] [--require-signature] [--isolated-source]
        [--preflight]
git2pkg --explain-learning
git2pkg --reset-learning
git2pkg --export-learning <dosya.json>
git2pkg --import-learning <dosya.json>
```

Başsız mod, tüm çalıştırmayı bir günlüğe yazar (`git2pkg-build-<repo>-<n>.log`)
ve çıkış koduyla biter. Derleme günlükleri bilinçli olarak İngilizcedir; böylece
hata bildirileri masaüstü dilinden bağımsız okunabilir.

## Belirlenimcilik, sınırlar ve gizlilik

- Yapay zekâ yok, LLM çağrısı yok, harici API yok. Aynı girdi, aynı kurallar.
- Ağ erişimi yalnızca derlemenin gerektirdiği yerde: Git klonu, konteynerdeki
  dağıtım depoları ve yalnızca açıkça `vendor` işaretli paketler için PyPI.
- Konteyner tek kullanımlıktır; ana sistem değiştirilmez.
- Sınırlar: gömülü, mobil, IDE veya web uygulaması projeleri yok; mimariler arası
  derleme yok. Destek matrisi dışındaki şeyler çalışabilir, ancak test edilen
  kapsamın parçası değildir.

## Kısaca

`git2pkg` bir Git deposunu alır, yapısını ve yan izlerini algılar, hedef dağıtım
için yalıtılmış biçimde derler, eksik bağımlılıkları kanıtla çözer, tipik
derleme hatalarını kanıtlanmış kurallarla onarır ve kurulabilir bir paket
üretir. Öğrendikleri yerelde kalır, izlenebilir ve paylaşılabilir.
