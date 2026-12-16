# esxi2pve

[Türkçe](README.tr.md) | [English](README.md)

VMware ESXi sanal makinelerini Proxmox VE ortamına aktaran komut satırı aracı (CLI). Dört aktarım yöntemi, kalıcı günlükler, doğrulamalı disk aktarımı ve Türkçe/İngilizce arayüz sunar. Rust ile yazılmıştır ve `libesxi2pve` kütüphanesini kullanır.

## Dil seçimi

Türkçe ve İngilizce desteklenir. İlk boş olmayan değer şu sırayla kullanılır:

1. `ESXI2PVE_LANG` — yalnızca bu uygulama için açık dil seçimi.
2. `LC_ALL`
3. `LC_MESSAGES`
4. `LANG`

`tr`, `tr_TR.UTF-8`, `tr-TR` gibi değerler Türkçe seçer. İngilizce değerler, `C`/`POSIX`, desteklenmeyen diller veya hiçbir değişkenin tanımlanmamış olması İngilizce seçer. Boş değerler atlanır. Yüklü bir sistem yerel ayarı veya ek çeviri paketi gerekmez.

```console
ESXI2PVE_LANG=tr esxi2pve --help
ESXI2PVE_LANG=en esxi2pve --help
LANG=tr_TR.UTF-8 esxi2pve --help
```

Son örnekte daha yüksek öncelikli değişkenler ayarlıysa onlar geçerlidir. Etkileşimli onay Türkçe için `EVET`, İngilizce için `YES` ister. Her onayda ilk giriş dahil üç deneme hakkı vardır. `--yes` her iki dilde de iki onayı kabul eder. Yardım, uygulama hataları, açıklayıcı günlükler ve `RECOVERY.txt` seçilen dilde yazılır. Komutlar, seçenekler, JSON alan adları, aşama kimlikleri ve dosya adları değişmez. `state.json` ve olay günlüklerinde `language` alanı `tr`/`en` değerini kaydeder. Mevcut kayıtlar sonradan başka dile çevrilmez. SSH/QEMU/PVE ve işletim sistemi kaynaklı ham çıktı/hatalar değiştirilmez.

## Kaynaktan derleme

Depo, tek Cargo çalışma alanında (workspace) iki paket içerir:

```text
esxi2pve/
├── Cargo.toml
├── Cargo.lock
├── crates/
│   ├── libesxi2pve/   aktarım kütüphanesi
│   └── esxi2pve/      komut satırı uygulaması
└── README.md
```

```console
cd esxi2pve
cargo build --offline --release
./target/release/esxi2pve --help
```

amd64 (`x86_64-unknown-linux-gnu`) için `.cargo/config.toml`, `-C target-feature=+crt-static` ayarıyla glibc tabanlı, konumdan bağımsız sabit bağlı çalıştırılabilir dosya (static PIE) üretir. Rust 1.89 veya yenisi, bağlayıcı (linker) ve glibc sabit arşivleri gerekir. Debian üzerinde bu arşivler normalde `libc6-dev` paketindedir. Diğer hedefler kendi derleme yapılandırmasını gerektirir.

Cargo komutunu depo kökünde çalıştırın; böylece `.cargo/config.toml` okunur. Başka bir dizinden `--manifest-path` kullanırsanız depo yapılandırmasını `--config` ile de belirtin. Sabit bağlamayı `file` ve `readelf` ile denetleyebilirsiniz: ikili `static-pie linked` göstermeli; dinamik yükleyici (`INTERP`) ve paylaşımlı kütüphane bağımlılığı (`NEEDED`) içermemelidir.

Oluşan `esxi2pve` ikilisini hedef PVE düğümüne taşıyın. Rust çalışma zamanı veya ayrı Rust kütüphane dosyası gerekmez. Harici SSH/QEMU/PVE araçları hedefte bulunmalıdır. İki paket kökteki kilit dosyasını, derleme yapılandırmasını ve sürüm profilini paylaşır. Varsayılan paket CLI'dir; ikisi için `--workspace`, yalnızca kütüphane için `-p libesxi2pve` kullanın.

Bash tamamlayıcısı geçerli kabuğa yüklenebilir veya Debian `bash-completion` paketiyle sistem geneline kurulabilir:

```console
source <(esxi2pve completion bash)
esxi2pve completion bash > /etc/bash_completion.d/esxi2pve
```

Sabit değerler, seçenekler ve dizinler tamamlanır. PVE üzerinde `--storage`, `--bridge` ve `--san-lun` önerileri `pvesm status`, Linux köprüleri ve dm-multipath WWID'lerinden alınır.

## Gereksinimler

Hedef PVE üzerinde root, kullanılmayan VMID, etkin depolama ve Linux ağ köprüsü gerekir.

Ortak yerel araçlar `ssh`, `qemu-img`, `qemu-nbd`, `qm`, `pvesm` ve `kill` komutlarıdır. `migrate`, hedefle ilgili görevleri denetlemek için PVE'nin `pvenode` aracını da kullanır. SSHFS erişimi ayrıca `sshfs`, `fusermount3` ve `findmnt` kullanır. SAN erişiminde hedef türüne göre `lvm2` içindeki `pvs`, `findmnt`, `zpool` veya `btrfs` kullanılır. Hedefin yalnız ilgili ayarları `/etc/pve/storage.cfg` dosyasından okunur; yapılandırma günlük dosyasına kopyalanmaz. PVE'nin QEMU araçlarını `pve-qemu-kvm` paketinden, SSH istemcisini `openssh-client` paketinden kullanın. Eksik araçlar başlangıçta bildirilir.

ESXi üzerinde SSH, `vim-cmd`, `vmkfstools`, `esxcli`, `readlink`, `stat`, `dd`, `sha256sum` gerekir. Live Clone'un blok hash işlemi ESXi'nin yerleşik kabuğundaki `dd | sha256sum` boru hattını kullanır. `pipefail` desteklenmiyorsa işlem durur.

SSH sunucu anahtarı önceden doğrulanmış `known_hosts` içinde bulunmalıdır. Araç `StrictHostKeyChecking=yes` kullanır; sunucu anahtarını kendiliğinden kabul etmez. Önce mevcut anahtar/ssh-agent denenir. Başarısızsa gerçek terminalde OpenSSH parola sorar. Parola argüman, ortam değişkeni veya günlüğe yazılmaz. `--known-hosts` ve `--ssh-key` mutlak yol alır.

## Önce plan

Aşağıdaki IP, kimlik ve depolama adları örnektir:

```console
esxi2pve plan --method snapshot-iterative \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0 --iterations 0
```

Plan, günlük tutarak gerçek ESXi/PVE keşfi ve seçilen salt okunur kaynak erişiminin denetimini yapar. Varsayılan erişimde SSHFS/SFTP bağlantısı planın sonunda kaldırılır. Kaynak ve hedef VM'lerde yalnızca sorgu yapılır. `--method` yerine `--mode`, `snapshot-iterative` yerine `snapshot-delta` takma adı kabul edilir.

## Ana kopya ve yalnızca son fark

```console
esxi2pve migrate --method snapshot-iterative \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0 --iterations 0 \
	--start --health-tcp 192.0.2.30:443
```

Akış:

1. Hedef VMID yerel kilidi alınır, kaynak incelenir ve seçilen salt okunur kaynak erişimi doğrulanır. Uygulama onayından sonra kaynak kilidi alınır ve kaynak donanımı yeniden okunur.
2. Hedef VM kapalı ve `migrate` kilitli oluşturulur; yeni ham (raw) diskler ayrılır.
3. `vim-cmd vmsvc/snapshot.create VMID AD AÇIKLAMA 0 1` ile belleksiz, konuk dosya sistemi dondurma (quiesce) istenen snapshot alınır. Her diskin yeni descriptor'a geçtiği ve snapshot kimliği doğrulanır.
4. Donmuş ana disk `vmkfstools -i ... -d thin` ile klonlanır. `qemu-img convert -n` ile hedefe aktarılır; tam `qemu-img compare` yapılır. Yerel SHA-256 blok özetleri yalnız klon fark motoru taban olarak kullanacaksa (`live-clone` veya `--delta-engine clone`) alınır. Doğrulanmış geçici klon kaldırılır. Kaynak VM bu sırada çalışır.
5. Geçiş onayından sonra `vim-cmd vmsvc/power.shutdown VMID` ile düzenli kapanış istenir. Güç durumu sorgulanır. Zorla kapatma/reset yoktur.
6. Son snapshot descriptor'ının parent/CID zinciri doğrulanır. `qemu-img map` ile yalnızca üst katmanın veri veya sıfır içeren mantıksal bölgeleri seçilir.
7. Çözümlenen zinciri birden fazla bağımsız `qemu-nbd --read-only` süreci sunar (`--source-readers`, varsayılan 4). QEMU bir süreç içindeki VMDK okumalarını sıraya koyduğu için paralel okuma ayrı süreçler gerektirir. Rust NBD istemcisi mantıksal bölgeleri bu süreçlere dağıtır; her parçanın tek okuyucusu ve tek yazma sahibi vardır. Bölgeleri eşzamansız okuyup hedefte aynı mantıksal konumlara yazar. En fazla 64MiB gruplarda `fsync` ve SHA-256 ile geri okuma denetimi yapılır. Ayrı doğrulama günlüğü diske eşitlenir.
8. Diskler bağlanır; kaynak kapalı olduğu yeniden doğrulanır. `--start` varsa hedef açılır ve hizmet denetlenir.
9. Kaynak disk okumaları kapatılır ve kaynak kilidi bırakılır. Bu işin anlık görüntüleri (snapshot) varsayılan olarak ESXi'de bırakılır; `--remove-snapshots` verilirse birleştirilerek silinir.

Varsayılan olarak son fark aşamasında bütün disk taranmaz. Veri tutarlılığı, ilk tam karşılaştırma + sıralı parent/CID zinciri + uygulanmış farkların geri okunmasına dayanır. Parça doğrulaması yalnız planlanan bölgeleri kapsar; fark haritasında eksik kalan bir bölge fark edilmez. Uygulamanın düzenli kapanışının doğruluğu da gereklidir.

`--final-compare` (snapshot-iterative ve `--delta-engine qemu`) son farktan sonra, kaynak kapalıyken ve hedef bağlanıp başlatılmadan önce bağımsız tam disk karşılaştırması ekler. Donmuş son zincir ve hedef paralel okunup bayt bayt karşılaştırılır. Uyuşmayan 4 MiB bloklar `final-compare-N.json` dosyasına yazılır, aynı doğrulamalı aktarım motoruyla yeniden yazılır (`final-repair-N.verified.jsonl`) ve yeniden karşılaştırılır. Onarım, diskin %1'i ile 64 MiB'tan büyük olanıyla sınırlıdır; daha büyük uyuşmazlık veya ikinci uyuşmazlık işlemi durdurur. Parça doğrulamasının bir farkı kaçırdığını gösterdiği için her onarım uyarı olarak ve `state.json` içinde `final_compare_repaired_bytes` alanıyla bildirilir. Karşılaştırma bütün diski kesinti sırasında okur.

`--iterations 0` ön fark turunu kapatır. Varsayılan 6 tur, kaynak çalışırken ek snapshotlar alıp donmuş önceki katmanı sırasıyla uygular; tur farkı varsayılan 64MiB eşiğinin altına inince son geçişe gider. Yakınsama sağlanmazsa son fark büyük olabilir.

Terminal her disk ve aktarım aşaması için tamamlanan miktarı, toplamı ve ortalama hızı gösterir. Tam kopya miktarı QEMU'nun disk haritası ve bildirdiği yüzde üzerinden tahmin edilir. Aynalama PVE'nin bildirdiği miktarları, fark aktarımı ise kalıcı olarak doğrulanan baytları gösterir. Bu değerler ağ trafiği ölçümü değildir. Tam karşılaştırma ve SHA-256 taraması aktarımın ardından ayrı aşamalarda ilerler.

## Fibre Channel üzerinden SAN kaynağı

`snapshot-iterative` ve `--delta-engine qemu` ile `--source-backend san` seçilebilir. ESXi yönetimi SSH üzerinden yürür. Donmuş ana klon ve sıralı fark katmanlarının VMDK verisi PVE düğümündeki FC aygıtlarından okunur. Rust okuyucu VMFS5/VMFS6'yı doğrudan okur ve VMDK zincirini QEMU kullanmadan kendisi çözer: VMFSSPARSE ve SESPARSE katmanlarının grain dizinlerini ve tablolarını okuyup sanal diskin tek haritasını oluşturur ve bunu özel bir Unix NBD soketi üzerinden sunar. Tam kopya, fark bölgeleri ve `--final-compare` bu haritadan okur; değişmeyen taban bölgeleri grain grain değil büyük bloklarla okunur. Tam kopya da farklarla aynı parça doğrulamalı aktarım motorunu kullanır. Çözülmüş harita iş dizinine `ETİKET-native-map-N.json` olarak yazılır; zincir parmak izi ve harita özeti her adımdan sonra yeniden denetlenir.

ESXi veri depolarının LUN'ları PVE'de mevcut `dm-multipath` eşlemeleri olarak görünmelidir. `multipath -ll` çıktısındaki NAA/EUI tabanlı WWID'leri kullanın ve VM'nin bütün disklerinin ihtiyaç duyduğu her LUN için bir `--san-lun` verin. VMFS'nin kimliği (UUID), bölüm numarası ve extent sırası disk üst verisinden keşfedilir ve ESXi ile karşılaştırılır. Hedef depolamanın kaynak LUN'lardan ayrı olduğu, erişim bayrağını değiştirmeden önce ve hedef disk oluşturulduktan sonra denetlenir. Yerel LVM/LVM-thin, ZFS, Btrfs ve blok aygıtı görülebilen yerel dosya sistemi hedefleri incelenebilir. Fiziksel aygıt eşlemesi görülemeyen ağ depoları veya bilinmeyen hedef türleri güvenli ayırım doğrulanamadığı için reddedilir. Örnekteki `local-lvm` yerine ayrı bir LUN üzerindeki kalın tahsisli LVM depolaması da hedef olarak seçilebilir.

`plan` ve `migrate` eşleşen kaynak aygıtların ilk `ro` değerini `blockdev --getro` ile kaydeder. Yazılabilir bir eşlemeyi geçici olarak salt okunur (read-only) yapmak için önce `dmsetup` ile PVE'de kullanılmadığını doğrular, ardından `blockdev --setro` çalıştırır. Aynı düğümde aynı WWID'yi bir iş kullanabilir. Normal başarı ve hata çıkışlarında uygulama her aygıtı ilk durumuna döndürür ve sonucu doğrular. Erişim bayrağı PVE'deki ana dm-multipath aygıtına aittir. Uygulama VMFS verisini bu aygıttan bölüm ofsetleriyle okur.

```console
esxi2pve plan --method snapshot-iterative --source-backend san \
	--san-lun 3600000000000000000000000000000a1 \
	--san-lun 3600000000000000000000000000000a2 \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --bridge vmbr0
```

Eşleşmeleri planın terminal çıktısında ve `resources.jsonl` içindeki `san-extent` kayıtlarında inceleyin. Aktarım için aynı seçeneklerle `migrate` kullanın. Bir eşleşme, okuma veya doğrulama hatası işi durdurur. SAN yolunu üretimden önce kendi FC, ESXi ve PVE yapılandırmanızda bir sınama VM'siyle doğrulayın. [SAN okuma ayrıntıları ve destek sınırları](docs/architecture.tr.md#san-kaynağı).

`resources.jsonl` içindeki `san-ro-initial` ve `san-ro-restored` kayıtları WWID, eşleme yolu ve `ro` değerini içerir. Süreç zorla sonlandırılırsa doğrulanmış geri yükleme kaydı olmayan aygıtların güncel durumunu kontrol edin.

## Fark aktarım motoru

Kaynak okuma, hedef yazma ve kalıcı doğrulama sınırlı bir boru hattında (pipeline) örtüşür. Dengeli G/Ç denetleyicisi gözlenen hedef gecikmesi ve baskıya göre bekleyen kaynak isteklerini artırıp azaltır. Varsayılan okuma parçası en fazla 4 MiB, paralel kaynak okuyucu sayısı 4, başlangıç derinliği okuyucu sayısı kadar, üst sınır 16 ve veri tamponu bütçesi 128 MiB'dir.

`--source-readers 8 --io-max-depth 8 --io-memory-mib 64` gibi açık sınırlar verilebilir. Kalıcılaştırmadan sonra geri okuma varsayılan olarak `O_DIRECT` kullanır; destek aktarım öncesinde sınanır. `--verify-read buffered` açık seçimi sayfa önbelleğinden doğrulamaya izin verir ve uyarı yazar. Özet uyuşmazlığında yalnızca ilgili parça bir kez yeniden aktarılır; kaynak yeniden okuması ilk özetle aynı olmalıdır. İkinci uyuşmazlık, aygıt veya eşitleme hatası işlemi durdurur.

Akış, denetim sınırları, hata davranışı ve ölçüm dosyaları: [Aktarım motoru](docs/architecture.tr.md).

## Diğer yöntemler

| Yöntem | Akış | Kesinti ve doğrulama |
|---|---|---|
| `offline` | Düzenli kapat → tam kopyala → tam karşılaştır → hedefi hazırla | Bütün aktarım süresince kesinti; en sade akış |
| `live-clone` | Snapshot → donmuş klonu aktar → düzenli kapat → son zinciri yeniden klonla → 64MiB SHA-256 bloklarını karşılaştır → farklı blokları NBD ile uygula | Son klonlama ve iki uçtaki tam hash taraması kesinti süresine dahildir |
| `snapshot-iterative` | Donmuş ana klon → isteğe bağlı fark turları → düzenli kapat → son mantıksal fark | Küçük son farkla kısa kesinti hedefler; sabit süre garantisi yoktur |
| `live-mirror` | Düzenli kapat → uzak salt okunur disk + yerel qcow2 yazma katmanıyla hedefi aç → hizmeti doğrula → `qm move-disk` ile yerel diske canlı taşı → QMP ve kalıcı yapılandırmayı doğrula | Açılış uzak disk/ağ hızına bağlıdır; ölçülen ilk hizmet hazır olma süresi raporlanır |

Offline veya Live Clone için aynı örnekte `--method` değerini değiştirin, `--iterations` seçeneğini kaldırın.

Snapshot yönteminde `--delta-engine clone` açık seçimi de kullanılabilir: harita farkı yerine her donmuş zincir ESXi'de tam klonlanır ve hash blokları karşılaştırılır. Bu seçenek daha fazla alan, tarama ve süre gerektirir. Hatalarda kendiliğinden bu yönteme geçilmez.

## Canlı yansıtma (live mirror)

```console
esxi2pve migrate --method live-mirror \
	--esxi 192.0.2.10 --esxi-vmid 12 --vmid 212 \
	--storage local-lvm --staging-storage local \
	--start --health-tcp 192.0.2.30:443 --mirror-mib 64
```

Staging, hedef depolamadan farklı `dir` türünde, gerçek yerel ext2/3/4, XFS, Btrfs veya ZFS üzerinde olmalıdır. Bütün sanal disk kapasitesi +2GiB boş alan istenir; overlay en kötü durumda tamamen dolabilir. Her uzak disk için 64 rastgele 4KiB ve 16MiB ardışık örnek okuma yapılır. Varsayılan p95 sınırı 25ms, ardışık alt sınır 20MiB/s'dir. Bu örnek test uzun süreli performans garantisi değildir. Eşik aşılırsa hedef açılmaz.

Konuk yazmaları yerel qcow2 katmana gider. Önce hizmet denetimi geçer; sonra PVE'nin `qm move-disk --format raw --delete 0 --bwlimit ...` akışı QMP aynalama/pivot ve kalıcı yapılandırmayı yönetir. Hız üst sınırı, istenen hız ile ölçülen ardışık hızın yarısının küçüğüdür. MiB/s değeri PVE için KiB/s'ye çevrilir. Hata halinde canlı `dd` veya `qemu-img convert -U` geri dönüşü yoktur.

PVE kalıcı disk yolu ve QMP etkin disk kimliği, raw biçimi, backing bulunmaması ve işlerin bitmesi doğrulanır. Hizmet ikinci kez sınanır. Her ikisi geçtikten sonra `mirror-local.verified` yazılır. Kullanılmayan staging overlay `--delete 0` nedeniyle tutulur; incelemeden silmeyin.

**Başarısız Live Mirror hedefi silinemediğinde NBD/SSHFS süreçleri ve yerel overlay hâlâ hedef diskin bağımlılığı olabilir. `RECOVERY.txt` ve QMP/PVE disk yapılandırmasını inceleyin.**

## Hizmet ve donanım

`--start` kullanılmazsa doğrulanmış hedef kapalı bırakılır ve kesinti sona erdi sayılmaz. Live Mirror için `--start` zorunludur. CLI'nin `--health-tcp IP:PORT` denetimi yalnızca TCP bağlantısını sınar; hedef VM'ye ait adres/port verin. Veritabanı sorgusu gibi gerçek uygulama denetimi, kütüphanenin `with_health_check` Rust geri çağrısıyla (callback) eklenebilir. İlk hazır olma zamanı korunur; aynalama boyunca sürekli erişilebilirlik iddiası yoktur.

Kaynak PVSCSI/LSI, uygun PVE SCSI modeline eşlenir; diğerlerinde `--disk-bus`/`--scsihw` açık seçimi gerekir. BIOS/EFI ve Secure Boot etkinliği eşlenir. Kaynak NVRAM, özel Secure Boot anahtarları veya TPM durumu aktarılmaz; özel anahtar/önyükleme girdisi kullanan konuklar ek hazırlık gerektirebilir. Konuk sürücüsü yüklenmez, önyükleyici onarılmaz. İlk sıralı veri diski önyükleme diski kabul edilir. VMX snapshot konumunun veri diski dizininden farklı olduğu yapılandırmalar bu sürümde zincir doğrulamasında durabilir.

Sınırlar: 1..6 disk, en fazla 1 NIC; mevcut snapshot zinciri, RDM, independent/paylaşımlı disk/SCSI veri yolu, şifreleme, vTPM ve PCI geçişi reddedilir. Ham yazma hedefi yerel dosya veya blok aygıtı olmalıdır. Ceph'te ham yöntemler için krbd eşlemesi gerekir; librbd URI'ye kendiliğinden yazılmaz. PVE'nin canlı taşıma yolu farklı depolamaları destekleyebilir, fakat Ceph uçtan uca sınanmamıştır.

Snapshot öncesi datastore başına 16GiB rezerv, her klondan önce tam sanal disk kapasitesi +16GiB boş alan denetlenir. Bu sabit rezerv yazma hızına göre tükenebilir; aktarım sırasında datastore doluluğunu izleyin. Alan denetimi sürekli bir rezervasyon yapmaz.

## Kalıcı günlükler ve kurtarma

```text
/var/log/esxi2pve/İŞ.jsonl
/var/lib/esxi2pve/İŞ/
  state.json                  atomik yazılan aşama ve durum
  RECOVERY.txt                kurtarma bilgisi
  resources.jsonl             snapshot/klon/disk/NBD ve QMP envanteri
  commands/000001.argv.json   tam argüman dizisi
  commands/000001.stdout      yürütme sırasında yazılan çıktı
  commands/000001.stderr      yürütme sırasında yazılan hata/ilerleme
  commands/000001.result.json çıkış kodu ve zaman aşımı
  target-0.sha256.pending     hash taraması sürerken blok ilerlemesi
  final-ranges-0.verified.jsonl fsync sonrası doğrulanan fark blokları
  final-compare-0.json        --final-compare uyuşmayan bölgeleri
  final-repair-0.verified.jsonl onarılan bölgelerin doğrulama kayıtları
```

Olay zamanları Unix zamanı (epoch) olarak kaydedilir. `source_connection`, `source_inspection`, `source_mount`, `source_lock` ve `target_creation` ayrı aşamalardır. Başarısız komutun stderr sonundaki en çok 8 satır / 8KiB bölüm hata mesajına eklenir; tam dosya korunur. `RECOVERY.txt` oluşturma, başlatma, kapatma ve bağlama girişimlerinin gerçek durumunu gösterir; Live Mirror bağımlılık uyarısı yalnızca o yöntem başlatılmış ve henüz bağımsızlık doğrulanmamışsa yazılır. Dosyalar 0600, yeni özel dizinler 0700 izinleriyle oluşturulur. SSH parola istemi özel olarak günlüğe yönlendirilmez. Hedef oluşturma girişiminden önce `target_create_attempted`, başlatılmadan önce `target_start_attempted` kalıcı yazılır; süreç kesilse bile kurtarma kaydı önceki kopyaya körlemesine dönülmemesini söyler.

```console
esxi2pve status /var/lib/esxi2pve/İŞ
```

Bu komut kalıcı `state.json` dosyasını okur; canlı VM veya işin hâlâ çalıştığını sorgulamaz. Uzun QEMU işlemlerinde ilgili `.stderr`, yerel taramada `.sha256.pending` ve olay günlüğü büyür. Fark aktarımının doğrulama dosyası her grupta diske eşitlenir. Günlük rotasyonu/otomatik saklama süresi uygulanmaz; dosyaları yalnızca işlem tamamlandıktan sonra arşivleyin.

Aktarım başarılı veya başarısız bittiğinde uygulama aldığı `.esxi2pve.lock` kilidini bırakır. Varsayılan olarak kendi snapshotlarını ESXi'de bırakır; adlarını ve kimliklerini `resources.jsonl` içine `snapshot-kept` olarak yazar ve `RECOVERY.txt` içinde belirtir. Aynı kaynak için yeni bir snapshot işi başlatmadan önce bunları ESXi üzerinde birleştirin; yeni iş mevcut snapshot zincirini reddeder. `--remove-snapshots` verilirse kendi snapshotlarını kimlikleriyle `vim-cmd vmsvc/snapshot.remove` kullanarak en yeniden en eskiye birleştirir, ESXi görevlerinin bitmesini bekler ve snapshotların listeden kalktığını denetler. Kaynak VM yerinde kalır. Yarım kaynak klonları `resources.jsonl` envanterinde görülebilir.

Aktarım başarısızsa uygulama PVE hedefinin açıklamasındaki iş kimliğini doğrular, kendi `migrate` kilidini `qm unlock` ile kaldırır, çalışan hedefi durdurur ve `qm destroy` ile siler. Hedef açıldıysa PVE'de oluşan yeni yazmalar da silinir. Bağlanmamış disklerden yalnız bu işin tahsis ettiği doğrulanmış birimler temizlenir. Temizlik hataları diğer bağımsız adımları durdurmaz. Aktarım doğrulandıktan sonraki temizlik hatasında hedef korunur. `state.json` içindeki `transfer_verified`, `target_destroyed`, `remove_snapshots`, `snapshots_cleaned` ve `cleanup_errors` sonucu gösterir.

Kaynak kilidi işbirliğine dayalıdır. Aktarım boyunca başka snapshot/disk/donanım işlemi yapmayın. Süreç SIGTERM/SIGKILL veya elektrik kesintisiyle durursa `RECOVERY.txt` ve komut kayıtlarından temizlik durumunu denetleyin. Otomatik kaynak yeniden başlatma veya kaldığı yerden sürdürme (resume) yoktur.

## Uyumluluk

Disk düzeni, konuk sürücüleri, aygıt yazılımı (firmware) ve depolama türü aktarım uyumluluğunu etkiler. VMFS/SEsparse, VMware Tools ile dosya sistemi dondurma (quiesce), konuk açılışı, PVE canlı disk taşıması ve Ceph kullanılan kaynak/hedef yapılandırmasında doğrulanmalıdır. Üretim kullanımından önce aktarımın tamamını ve uygulama sağlık denetimlerini bir sınama VM'siyle doğrulayın. Otomatik disk ve akış sınamaları her ESXi/PVE ortamında uçtan uca uyumluluk anlamına gelmez.

## Sorun giderme

`read: Connection reset by peer` bir SSH/SFTP bağlantı sorununu gösterebilir. ESXi üzerinde SFTP bulunduğunu, SSH sunucu anahtarının doğrulandığını ve bağlantı hesabının VM dizinini okuyabildiğini kontrol edin. Başarısız komutun `.stderr` dosyasını ve `RECOVERY.txt` içeriğini inceleyin.

Temizlik tamamlanamadıysa `RECOVERY.txt`, `state.json` ve komut sonuçlarından hangi adımların bittiğini denetleyin. Var olan bir kaynak kilidi önceki veya eşzamanlı bir işe ait olabilir. Sahibi olan işin ve ona bağlı ESXi/PVE işlemlerinin sona erdiğini doğruladıktan sonra kalan boş kilit dizinini `rmdir` ile kaldırabilirsiniz.

## Paketler ve crates.io

Bu depodan iki ayrı paket yayımlanır: `libesxi2pve` kütüphane, `esxi2pve` komut satırı aracıdır. CLI bağımlılığında yerel yol ve sürüm gereksinimi birlikte bulunur; yayımlanan paket kütüphaneyi crates.io üzerinden çözümler.

Depo kökünde sınamaları çalıştırıp yerel paket arşivlerini oluşturabilirsiniz:

```console
cargo test --offline --workspace --all-targets
cargo clippy --offline --workspace --all-targets -- -D warnings
cargo package --workspace --allow-dirty
```

Önce kütüphaneyi yayımlayın; erişilebilir olmasını bekledikten sonra CLI'yi yayımlayın:

```console
cargo publish -p libesxi2pve --dry-run
cargo publish -p libesxi2pve
cargo publish -p esxi2pve --dry-run
cargo publish -p esxi2pve
```

Yayımlama için crates.io hesabı, kimlik doğrulaması ve paket adlarının sahipliği gerekir. Git gönderimi (push) crates.io yayını yapmaz. Yayından önce her arşivi inceleyin; kaynaklar, iki dilde benioku, lisans ve CLI çeviri kaynakları pakete dahil edilir.

Yayımlandıktan sonra `cargo install esxi2pve --locked` ile kurulabilir. Sabit bağlı amd64 GNU derlemesi için `RUSTFLAGS="-C target-feature=+crt-static" cargo install esxi2pve --locked --target x86_64-unknown-linux-gnu` kullanın; Cargo kurulumu bu deponun `.cargo/config.toml` dosyasını devralmaz. Harici PVE/SSH/QEMU araçları yine gereklidir.

## Geliştirme yönergeleri

Yapay zekâ ile geliştirme için depo kökündeki [AGENTS.md](AGENTS.md) ortak kılavuzdur. AGENTS.md desteği olan araçlar, çalışma konumuna göre [kütüphane](crates/libesxi2pve/AGENTS.md) ve [CLI](crates/esxi2pve/AGENTS.md) yönergelerini de okuyabilir. Kılavuz mimari sınırları, kod biçimini, veri tutarlılığını, dil/çıktı uyumluluğunu ve doğrulama komutlarını tanımlar. Diğer araçlarda bu dosyaları çalışma bağlamına ekleyin.

## Lisans

GNU GPL sürüm 3 veya daha yeni bir sürüm (`GPL-3.0-or-later`) ile lisanslanmıştır. Tam metin: [LICENSE](LICENSE).

## İş adları ve terminal çıktısı

İş dizinleri UTC başlangıç zamanı ve VM kimlikleriyle adlandırılır. Örnek:

```text
/var/lib/esxi2pve/2026-10-24T103000.123456789Z_esxi-72_pve-108281_p3832933/
```

Tarih-saat UTC'dir (Z); ardından kaynak ESXi VMID ve hedef PVE VMID gelir. Ad seçilen dilden bağımsızdır. Dokuz basamaklı nanosaniye ve süreç kimliği (PID) her adda bulunur; biçim sabittir. Dizinler atomik olarak ayrılır; aynı ad varsa hata verilir. Eski işler yeniden adlandırılmaz veya üzerlerine yazılmaz. Olay günlüğü aynı iş adı ve .jsonl uzantısını kullanır. Kaynak sunucu ve diğer iş bilgileri state.json içinde bulunur.

Terminal iletileri PVE düğümünün yerel saatini UTC ofsetiyle, çevrilmiş aşama/seviye adlarını, kısa komut açıklamalarını ve geçen komut süresini gösterir. İlerleme yüzdesi ilk ve son kayıtta, arada en sık iki saniyede bir gösterilir. --verbose tam komut argümanlarını, sonuç dosyası yollarını ve her ilerleme olayını gösterir.

Debian coreutils içindeki GNU date, sistem saat dilimini veya TZ değerini çözümler; UTC ofseti bulunduğu dakika için önbelleğe alınır. date yoksa veya başarısızsa terminal saatleri açıkça UTC'ye (Z) döner. Her olay için ayrı süreç başlatılmaz.

JSONL olay alanları, ham aşama kimlikleri, epoch zamanları ve commands/*.argv.json, stdout, stderr, result.json dosyaları biçimlerini ve tüm kayıtları korur. Ekran ilerlemesini seyrekleştirmek kalıcı günlükten kayıt eksiltmez. Terminal iletileri stderr'e yazılır. Sonuç ve status çıktısı terminalde insan okunurdur; --json JSON'u zorlar, stdout dosyaya/boruya yönlendirilince otomatik JSON kalır. status eski ve yeni iş dizinlerini okuyabilir; canlı VM durumu yerine kayıtlı durumu gösterir.
