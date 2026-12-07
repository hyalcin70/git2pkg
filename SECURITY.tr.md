Diller: [English](SECURITY.md) · [Deutsch](SECURITY.de.md) · **Türkçe** · [Español](SECURITY.es.md) · [Français](SECURITY.fr.md)

# Güvenlik Politikası

`git2pkg` güvenilmeyen depoları konteynerler içinde derler ve yerel paketler
üretir. Güvenlik bildirimleri ciddiye alınır; ancak bu küçük, bakımcılar
tarafından yürütülen bir projedir: Aşağıdaki süreler iyi niyetli hedeflerdir,
ticari bir garanti değildir.

## Desteklenen sürümler

Güvenlik düzeltmeleri, [Releases](https://github.com/hyalcin70/git2pkg/releases)
sayfasındaki en son yayımlanmış sürüm için sağlanır; güncel beta serisi dahil.
Daha eski alfa veya beta sürümleri desteklenmez. Bildirmeden önce sorunun en son
sürümde hâlâ oluşup oluşmadığını kontrol et.

## Güvenlik açığı bildirme

**Güvenlik sorunu için lütfen herkese açık bir issue açma.**

GitHub'ın gizli güvenlik açığı bildirimini kullan:

1. <https://github.com/hyalcin70/git2pkg/security/advisories/new> adresini aç.
2. Sorunu açıkla ve aşağıdaki bilgileri ekle.
3. Üçüncü taraf verileri, kimlik bilgilerini veya kişisel bilgileri ekleme.

Bildirimler Almanca, Türkçe veya İngilizce yazılabilir. Diğer diller memnuniyetle
karşılanır, ancak işlenmesi daha uzun sürebilir.

Gizli form kullanılamıyorsa, gizli bir kanal isteyen asgari bir herkese açık
issue aç. Bu issue'ya exploit ayrıntıları, etkilenen sunucular veya kavram
kanıtı kodu yazma.

## Neleri eklemelisin

- `git2pkg --version` çıktısı, ana makine dağıtımı ve sürümü,
- konteyner motoru (Podman veya Docker) ve sürümü,
- hedef biçim ve imaj (örneğin `arch`, `debian:13`, `fedora:45`),
- asgari bir yeniden üretim: depo URL'si veya küçük bir sentetik depo, komut
  satırı ve başarısız olan adım,
- gözlenen ve beklenen davranış,
- etki: kod yürütme, yol geçişi, yetki yükseltme, veri ifşası, hizmet engelleme,
  paket bütünlüğü vb.,
- sırlar, tokenlar ve kişisel yollar temizlenmiş ilgili günlük satırları.

## Ne bekleyebilirsin

- Yaklaşık yedi gün içinde bir alındı bildirimi.
- Bildirim yeniden üretildikten sonra bir değerlendirme ve sonraki adımlar.
- Uygun bir sonraki sürümde düzeltme; zamanlama önem ve karmaşıklığa bağlıdır.
- Koordineli açıklama: Duyuru, düzeltmeden veya kararlaştırılan süreden sonra
  yayımlanır.
- İstersen duyuruda adının anılması.
- Bug bounty yoktur.

## Kapsam

Kapsam, `git2pkg`in kendisindeki güvenlik açıklarıdır; örneğin:

- depo URL'leri, ref'ler, paket adları, derleme çıktısı veya üretilen kabuk
  betikleri üzerinden komut enjeksiyonu,
- çalışma alanları, önbellekler, sahneleme ağaçları, günlük dosyaları veya paket
  içeriklerinde yol geçişi veya güvensiz sembolik bağlantı işleme,
- güvensiz geçici dosyalar veya izinler,
- öğrenme deposu, dışa aktarılan kurallar veya içe aktarılan dosyalardaki
  doğrulama boşlukları,
- ana makine verilerini açığa çıkaran konteyner çağrıları ve bağlama işlemleri,
- ana makine dosyalarının, kimlik bilgilerinin veya ortam değişkenlerinin
  günlüklere ya da paketlere sızması.

Kapsam dışı:

- derlenen projedeki güvenlik açıkları — bunları upstream'e bildir,
- Podman, Docker, çekirdek veya dağıtım paketlerindeki güvenlik açıkları,
- zaten ele geçirilmiş bir ana makine veya root erişimi gerektiren sorunlar,
- güven sınırını aşmayan eksik sertleştirme.

## Kaynak bütünlüğü

Depo önbelleği hataya kapalı biçimde yenilenir: başarısız bir `fetch`, reset
veya clean derlemeyi durdurur, `git fsck` ve temiz bir `git status` geçmek
zorundadır ve derleme çalışma alanı doğrulanmış commit ile eşleşmelidir. İstenen
ref, onun için alınan commit ile karşılaştırılır; tam bir commit kimliği karakter
karakter eşleşmelidir. Ana makine tarafındaki Git de sertleştirilmiştir: kancalar
ve depo tarafından denetlenen `core.fsmonitor` devre dışıdır
(`-c core.hooksPath=/dev/null -c core.fsmonitor=false`) ve komut
çalıştırabilecek yerel yapılandırma anahtarları (`core.sshCommand`,
`credential.helper`, `filter.*`, `submodule.*.update`, include'lar) önbellek
güncellenmeden önce kaldırılır.

İsteğe bağlı sertleştirme:

- `--require-signature` (GUI: "İmzalı etiket veya commit iste"), Git
  `verify-tag`/`verify-commit` ile kaynağı GPG anahtarlığınızdaki bir anahtarla
  kabul etmezse derlemeyi reddeder.
- `--isolated-source` (GUI: "İzole kaynak ağacından derle"), doğrulanmış
  commit'i `git archive` ile açar; derleme ağacında `.git`, kanca veya yerel Git
  yapılandırması bulunmaz. Derleme sırasında `git describe` çağıran projeler
  normal modu gerektirir.

Bu denetimler git2pkg'in verilen URL için neyi aldığını kanıtlar. Ele geçirilmiş
bir üst kaynağı güvenilir yapmaz ve üretilen paketi imzalamanın yerini tutmaz.

## Önemli: derleme betikleri güvenilmezdir

`git2pkg`, projenin kendi derleme betiklerini bir konteyner içinde çalıştırır.
Konteyner riski azaltır ancak tam bir güvenlik sınırı değildir. Mümkünse rootless
Podman kullan, yalnızca güvendiğin depoları derle ve `git2pkg`in oluşturduğunun
ötesinde ana makine bağlaması ekleme.

## Güvenli liman

İyi niyetli güvenlik araştırmaları memnuniyetle karşılanır. Sana ait olmayan
verilere erişme, üçüncü taraf hizmetleri aksatma veya sahibi olmadığın ya da
izin vermediğin altyapıya karşı test yapma.
