# Aktarım motoru

[English](architecture.md) | [Türkçe](architecture.tr.md)

Fark aktarım motoru, donmuş bir kaynak disk zincirinin seçilmiş mantıksal bölgelerini yerel ham dosyaya veya blok aygıtına uygular. QEMU disk biçimini çözümler; kaynak okumalarını, hedef yazmalarını, SHA-256 doğrulamasını ve kalıcı doğrulama kayıtlarını Rust yönetir. SSHFS erişiminde ilk tam kopya ve karşılaştırma QEMU üzerinden yürütülür. SAN erişiminde VMDK zinciri yerel olarak çözülür ve QEMU kullanılmaz (bkz. [SAN kaynağı](#san-kaynağı)).

## İş akışı

```text
Donmuş kaynak + doğrulanmış descriptor/CID zinciri
    ↓
Örtüşmeyen mantıksal bölgeleri en fazla 4 MiB parçalara ayır
    ↓
Aynı donmuş zinciri sunan paralel NBD okuyucularına eşzamansız okuma istekleri
    ↓
Bellek bütçesiyle sınırlı veri kuyruğu
    ↓
Kaynak SHA-256 → hedefte aynı adrese yaz
    ↓
Yazması bitmiş parçaları kalıcılaştırma grubuna al
    ↓
fsync → hedefi geri oku → SHA-256 karşılaştır
    ├─ Eşleşti → doğrulama kaydını yaz ve fsync
    └─ Uyuşmadı → kaynağı yeniden oku; ilk özetle aynı mı?
                     ├─ Hayır → hata
                     └─ Evet → bir kez yaz, fsync, geri oku ve doğrula
    ↓
Bütün plan kalıcı doğrulandı, bekleyen iş yok → tamamlandı
```

Kaynak olay döngüsü (event loop), bir veya daha fazla NBD bağlantısında bloke etmeyen istek/yanıt çoğullaması (async multiplexing) kullanır. Her bağlantı, aynı salt okunur donmuş zinciri sunan ayrı bir `qemu-nbd` sürecine aittir. QEMU bir süreç içindeki VMDK okumalarını sıraya koyduğundan paralel okuma ayrı süreçler gerektirir. Yeni parça en az bekleyen isteği olan okuyucuya gider. Sırası değişen yanıtlar her bağlantıda istek kimliğiyle doğru adreslere eşleştirilir. Yazıcı iş parçacıkları (thread) giriş kuyruğunu paylaşır; her parça tek yazıcıya düşer ve kaynak özeti konumsal yazmadan önce hesaplanır. Ayrı bir kalıcılaştırma işçisi her grubu `fsync` eder, parçaları paralel geri okuyup özetler ve ancak bundan sonra grubu doğrulama günlüğüne ekler. SHA-256 CPU sınırlı olduğu için yazıcılar ve geri okuma işçileri ayrı ayrı CPU iş parçacıklarının yarısına kadar, en fazla 8 işçi kullanır. Ek bir eşzamansız çalışma zamanı (async runtime) gerekmez.

Bu aşamalar farklı gruplar üzerinde örtüşür. Önceki grup doğrulanırken sonraki grubun okumaları ve ayrık adreslerdeki yazmaları ilerleyebilir. Bir turun her bölgesinin tek sahibi vardır. Diskler ve snapshot turları bağımlılık sırasıyla tamamlanır; farklı kaynak nesilleri aynı hedef adresine eşzamanlı uygulanmaz. QEMU haritasındaki sıfır bölgeleri de aktarım planına dahildir.

## Sınırlar ve G/Ç dengesi

| Ayar | Varsayılan |
|---|---:|
| Kaynak okuma parçası | En fazla 4 MiB |
| Paralel kaynak okuyucu | 4; `--source-readers` ile 1..16 |
| İlk bekleyen okuma sayısı | Okuyucu sayısı, en az 2; üst sınırla kısıtlı |
| Okuma derinliği üst sınırı (tüm okuyucular) | 16; `--io-max-depth` ile 1..64 |
| Veri tamponu bütçesi | 128 MiB; `--io-memory-mib` ile 16..1024 MiB |
| Kalıcılaştırma grubu | En fazla 64 MiB veya 4096 parça |
| Hedef başına eşzamanlı kalıcılaştırma | 1 |
| Kaynak NBD okuma zaman aşımı | 120 saniye; kütüphanede ayarlanabilir |
| Geri okuma | Doğrudan G/Ç; `--verify-read direct` |

Yazıcı 100 ms boyunca yeni parça almazsa kısmi grubu da gönderir. Grup eşitlenmeden önce o gruba ait bütün yazmaların bitmiş olması gerekir. Grubun bütün parçaları doğrulandıktan sonra doğrulama kayıtları yazılıp eşitlenir. Yeni günlük dosyalarının dizin girişleri de eşitlenir. Başarı ve ilerleme, yalnızca bu kalıcı kayıtları tamamlanmış veriyi sayar.

Bellek bütçesi bekleyen kaynak okumalarını, yanıtları ve yazma kuyruğundaki veriyi sınırlar; geri okuma ve tekrar için ayrıca aynı bütçeden pay ayrılır. Grup üst verileri de parça sayısıyla sınırlıdır. Bu seçenek tüm süreç belleği veya çekirdeğin sayfa önbelleği için üst sınır değildir.

Dengeli denetleyici saniyelik pencerelerde hedef yazma/geri okuma gecikmesini, `fsync` süresini, hedef aygıt kuyruğunu ve Linux G/Ç baskısını (PSI) değerlendirir. Hedef yazma/geri okuma p95 değeri 100 ms'yi, grup `fsync` p95 değeri 1 sn'yi veya aygıt kuyruğu 32'yi aşarsa pencere yoğundur. PSI bütün düğümü ölçer ve aracın kendi kaynak ve geri okuma beklemelerini de içerir. Bu yüzden yalnız 25 ms üstü hedef gecikmesi veya 8 üstü aygıt kuyruğu eşlik ediyorsa pencereyi yoğun sayar. İki ardışık yoğun pencerede yeni okuma derinliği yarıya iner ve 4 MiB başına 5–100 ms gönderim gecikmesi eklenir; küçük parçalar orantılı olarak daha az bekler. Yazıcı birikmesi zaten bellek bütçesiyle sınırlıdır; derinlik artışını durdurur ama okumayı kısmaz. Üç uygun kararlı pencereden sonra önce gecikmeyi azaltır, sonra derinliği bir artırmayı dener. Derinlik denemesi en az %5 hız kazandırmazsa önceki değere döner. Çalışan istekler iptal edilmez; yeni gönderimler kısılır.

Yerel aygıt ve PSI ölçümleri, aynı SAN/depolamayı kullanan diğer düğümlerin bütün yükünü göstermez. Bulunamayan ölçümler JSON'da `null` olur. Bu mekanizma diğer VM'lerde sıfır gecikme garantisi vermez; gözlenen baskıya göre ihtiyatlı davranır.

## Kalıcılık ve geri okuma

Varsayılan doğrulama, Linux `O_DIRECT` ile çekirdek sayfa önbelleğini atlayarak geri okur. Güvenli Rust ile hizalı tampon kullanılır; sektör boyutunda küçük parçalar ve disk sonu desteklenir. Hedef ayrıldıktan sonra, kaynak VM kapatılmadan önce bu okuma yolu denenir. Destek yoksa işlem durur; sessizce önbellekli okumaya geçilmez.

`--verify-read buffered` açıkça seçilirse normal geri okuma kullanılır ve uyarı kaydedilir. Bu okuma sayfa önbelleğinden karşılanabilir. Her iki yöntemde de önce `fsync` beklenir; yazılımın güvencesi depolamanın bildirdiği kalıcılık davranışına dayanır. Doğrudan okuma, donanımın elektrik kesintisindeki davranışını fiziksel olarak sınamaz.

## Hata ve kontrollü tekrar

Özet uyuşmazlığında yalnızca sorunlu parça bir kez yeniden aktarılır. Kaynak tekrar okunur ve ilk kaynak özetiyle karşılaştırılır. Kaynak değişmişse beklenen özet değiştirilmez; işlem durur. Kaynak aynıysa hedef yeniden yazılır, eşitlenir ve tekrar doğrulanır. İkinci uyuşmazlık hatadır. Her disk/fark turunda en fazla üç böyle tekrar yapılır; dördüncü uyuşmazlık işlemi durdurur. İlk uyuşmazlık ve tekrar sonucu ayrı kalıcı kayıtlara yazılır.

Okuma/yazma aygıt hatası, kaynak zinciri hatası, dolu disk, izin veya `fsync` hatası otomatik tekrar edilmez. Descriptor zincirinin parmak izi aktarım öncesi ve sonrası karşılaştırılır. Donmuş kaynak zincirini aktarım boyunca başka araçlarla değiştirmeyin.

Hata halinde yeni gönderimler durur. Bütün yerel yazıcı ve doğrulama işçileri bitmeden işlev dönmez; sahipsiz arka plan hedef yazması bırakılmaz. Çekirdekte bloke olmuş G/Ç beklemeyi uzatabilir. Zaman aşımı alttaki işlemin iptal edildiği anlamına gelmez. Aktarım motoru hata dönünce iş sonu temizliği başlar ve tanı kayıtları korunur.

## Son karşılaştırma

Parça doğrulaması yalnız planlanan bölgeleri kapsar. `--final-compare` (snapshot-iterative, `--delta-engine qemu`) seçildiğinde, son farktan sonra ve hedef bağlanıp başlatılmadan önce, kaynak kapalıyken her disk donmuş son zincirle bayt bayt karşılaştırılır. Her kaynak okuyucusuna bir işçi ve bir NBD bağlantısı düşer; hedef okuması aktarımdaki geri okuma yöntemini kullanır. Herhangi bir okuma hatası karşılaştırmayı durdurur; eksik kapsam asla eşitlik sayılmaz.

Uyuşmayan 4 MiB bloklar birleştirilip `final-compare-N.json` dosyasına yazılır. Toplamları diskin %1'i ile 64 MiB'tan büyük olanını aşmıyorsa yukarıdaki aktarım motoruyla (hash, `fsync`, geri okuma, `final-repair-N.verified.jsonl`) yeniden yazılır ve yeniden karşılaştırılır. Daha büyük uyuşmazlık veya ikinci uyuşmazlık, hedef başlatılmadan işlemi durdurur. Onarımlar uyarı olarak günlüğe, `final-compare-repaired` kaynağı olarak envantere ve `state.json` içinde `final_compare_repaired_bytes` alanına yazılır. Onarım, parça doğrulamasının bir farkı kaçırdığını gösterir; kaynak ve depolama incelenmelidir. Zincir parmak izleri karşılaştırmadan önce ve sonra denetlenir.

## İşlenebilir kayıtlar

`final-ranges-0.verified.jsonl` gibi doğrulama dosyaları şu alanları taşır:

- `offset`, `length`, `sha256`: doğrulanan mantıksal bölge ve ilk kaynak özeti.
- `attempt`: ilk aktarım için 0, başarılı tekrar için 1.
- `verification`: `direct` veya `buffered`.

Yan dosyalar `final-ranges-0.verified.metrics.jsonl` ve `final-ranges-0.verified.retries.jsonl` biçiminde adlandırılır. Ölçümler planlı/doğrulanmış baytları, okuma isteklerini, en yüksek bekleyen istek/tampon kullanımını, derinliği, tekrar sayısını ve aşama sürelerini kaydeder. Saniyelik kayıtlarda yerel baskı, gönderim gecikmesi ve kaynak bayt sayısı da bulunur. Sürelerin `*_us` alanları birikimli mikrosaniyedir; eşzamanlı okumalar örtüştüğünden toplamları gerçek geçen süreye eşit değildir. `elapsed_ms` duvar saati süresidir.

Bu kayıtlar otomatik kaldığı yerden sürdürme (resume) sağlamaz. İş başlatılırken mevcut kaynak snapshot zinciri reddedilir. İşin snapshotları varsayılan olarak ESXi'de bırakılır ve kaydedilir; `--remove-snapshots` kapanışta birleştirir. Son aşamada bağımsız tam disk hash taraması otomatik yapılmaz. Hedefin açılması ve uygulama hizmetinin sağlıklı olması ayrı denetimlerdir.

## SAN kaynağı

```text
ESXi üzerinden SSH ile VMX, descriptor, snapshot ve güç yönetimi

PVE'deki salt okunur dm-multipath LUN'ları
    → GPT/MBR bölümü ve VMware LVM extent dizisi
    → VMFS5/VMFS6 dosya ve blok eşlemesi
    → Yerel VMDK zincir çözümleme (VMFS/FLAT, VMFSSPARSE, SESPARSE)
    → Özel salt okunur NBD soketinde tek sanal disk
    → Ham hedef, fsync, geri okuma ve doğrulama kaydı
```

`plan`, ESXi'nin bildirdiği her VMFS UUID'sini, LUN kimliğini, bölüm numarasını ve extent sırasını eşler. VMware LVM'in birim kimliği, aygıt tablosu, fiziksel kapsamı ve birim üstündeki VMFS UUID'si ayrıca okunur. Hedef LVM fiziksel aygıtları, ZFS havuz aygıtları, Btrfs üyeleri ve yerel dosya sistemi aygıtları kaynak erişim bayrağı değiştirilmeden önce kaynak WWID'leriyle karşılaştırılır. Fiziksel arka ucu görünmeyen hedef depolama türleri SAN kipinde reddedilir. Yeni ham diskler oluşturulduktan sonra da kaynak LUN çakışması denetlenir.

Her kaynak WWID PVE düğümünde bir dosya kilidiyle tutulur. Ana eşlemenin `blockdev --getro` ile okunan değeri, `--setro` öncesinde kaydedilir. Yazılabilir eşlemelerde `dmsetup` açık kullanıcıları denetler, kullanılmayan `kpartx` bölüm eşlemeleri kabul edilir. `blockdev` komutları açılmış kaynak aygıtına bağlı dosya tanımlayıcısını kullanır. Eşleme kimliği ve salt okunur bayrağı okuma sırasında yeniden denetlenir. Okuyucular kapandıktan sonra uygulama gereken `--setrw` veya `--setro` işlemini yapar ve `--getro` ile doğrular. Bir aygıttaki geri yükleme hatası diğer aygıtları durdurmaz.

VMFS kaynak okumaları PVE sayfa önbelleğini atlayan `O_DIRECT` ile yapılır. Rust okuyucu dosya tanımlayıcılarını ve ayırma haritalarını çözümler. VMDK boyutları ve descriptor içerikleri SSH üzerinden görülen değerlerle karşılaştırılır. Ardından zincir yerel olarak çözülür: VMFSSPARSE (COWD) ve SESPARSE grain dizinleri ve tabloları bir kez okunur, her başvurunun sınırları denetlenir ve katmanlar üstten tabana, her girdisi bir dosya ofsetini veya sıfırı gösteren tek sıralı haritaya indirgenir. Ayrılmamış grain alttaki katmana düşer; SESPARSE sıfır ve SCSI-UNMAP grainleri, QEMU'nun VMDK sürücüsündeki gibi alttaki katmanı örter. Taban ham VMFS/FLAT extent olmalıdır. Bilinmeyen başlık değerleri, yeniden oynatılması gereken günlük veya dosya dışına başvuru işi durdurur. SESPARSE `reserved1` alanı 0 veya 0x200 olabilir; güncel ESXi donmuş katmanlarda da 0x200 yazar ve bu zincirler ESXi'de birleştirilmiş disklerle bayt bayt karşılaştırılarak doğrulanmıştır.

Fark bölgeleri, haritada üst katmana ait (veri veya sıfır) girdilerdir; QEMU haritasındaki `depth=0` kuralıyla aynıdır. Her adımda bir özel NBD sunucusu haritayı varsayılan dışa aktarım adıyla sunar; her kaynak okuyucusu kendi bağlantısını açar ve okumalar doğrudan eşlenen VMFS bloklarına gider. Harita `ETİKET-native-map-N.json` dosyasına yazılır. Her adımdan sonra descriptor'lar, fiziksel eşleme parmak izi ve çözülmüş haritanın SHA-256 özeti yeniden hesaplanır ve değişmemiş olmalıdır. NBD sunucusu kendi işçilerinin bitmesini bekleyerek kapanır. `--io-memory-mib` mantıksal aktarım boru hattının bütçesidir. NBD sunucusunun ayrı, istek başına 4 MiB ve bağlantı sayısıyla sınırlı tamponları bulunur.

Yerel okuyucu testlerde rastgele VMFSSPARSE/SESPARSE zincirlerinde ve VMFS5/VMFS6 görüntülerinde QEMU ile karşılaştırılır; SAN yolunda QEMU kullanılmaz.

Desteklenen SAN düzenleri, 512 veya 4096 bayt mantıksal sektörlü GPT ve 512 bayt sektörlü birincil MBR bölümleri üzerindeki VMFS5/VMFS6 birimleridir. Çok LUN'lu birimler ve birden fazla veri deposundaki VM diskleri için bütün gerekli NAA/EUI tabanlı WWID'ler verilmelidir. VMDK için ham VMFS/FLAT extent'leri ile VMFSSPARSE ve SESPARSE farkları desteklenir. VMFS-L, VMFS6 kısmi TBZ (to-be-zeroed) maskeleri ve çözümlenemeyen yerleşimler hata ile durur.

VMFS6 bir dosyayı küçük mantıksal bloklarla adreslerken depolamada büyük dosya blokları (LFB) kullanabilir. Okuyucu işaretçiyi mantıksal blok boyutuyla seçer, fiziksel blok içindeki ofseti adres türüne göre hesaplar ve bir sonraki mantıksal blokta işaretçiyi yeniden çözer. Dosya üst verisine göre sıfırlama birimi (TBZ granularity) mantıksal blokla aynı boyuttaysa `0x01` maskesi o mantıksal bloğun tamamını sıfır olarak sunar.

Dosyaların dondurulması ve yazmaların SAN'a görünür olması ESXi snapshot ve düzenli kapanış işlemlerine dayanır. Aktarım boyunca başka bir işlemle kaynak diskleri taşıma, snapshot birleştirme, disk genişletme veya LUN yapılandırması değişikliği yapmayın. Canlı veri deposundaki bu okumaları üretimden önce aynı SAN ve ESXi sürümünde bir sınama VM'siyle doğrulayın.
