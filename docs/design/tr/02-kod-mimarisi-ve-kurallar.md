# Kod mimarisi ve kurallar

Bu sekme Columnite'ın kod yapısını, kalıcı biçimlerini ve uyulacak kuralları tanımlar. Crate'ler `columnite-` önekini taşır; sunucu ikilisinin adı `columnite`, yönetim aracının adı `columnitectl`'dir.

## Kesinleşen kararlar

Aşağıdaki on karar mimarinin geri kalanını belirler. K1–K3, K9 ve K10 proje sahibinin kararıdır; K4–K8 bu kararlardan türetilmiş tasarım seçimleridir ve her biri bir ADR olarak depoya girer.

| No | Konu | Karar | Doğrudan sonucu |
| --- | --- | --- | --- |
| K1 | Uyum | Postgres wire protokolü v3 ve Postgres'e yakın ama bağımsız bir SQL lehçesi. Birebir Postgres uyumu hedef değil. | Postgres sürücüleri bağlanır. `pg_catalog`'un tamamı, PL/pgSQL ve Postgres eklentileri yoktur. |
| K2 | Platform | Yalnızca Linux (x86-64 ve aarch64), çekirdek 6.1 ve üzeri | Tek I/O arka ucu: io\_uring ve O\_DIRECT. Taşınabilirlik katmanı yazılmaz. |
| K3 | Gem sırası | analytics, sonra agent (vector ile birlikte), sonra realtime, sonra search | Çekirdek ilk günden analitik için tasarlanır; branch için gereken sayfa dolaylaması Faz 1'de kurulur. |
| K4 | Yürütme motoru | Kendi vektörize motoru. DataFusion ürüne girmez; DuckDB ve PostgreSQL yalnızca test karşılaştırma ölçütü olarak kullanılır. | Tek tip sistemi ve tek ifade değerlendirici; OLTP ve analitik yol aynı sonucu verir; ikili küçük kalır. |
| K5 | Çalışma zamanı | Kendi ince çalışma zamanı: çekirdek başına işçi ve işçi başına io\_uring halkası. Çekirdek crate'lerde tokio yoktur. | Deterministik simülasyon için saat, disk, ağ ve zamanlama tam kontrol altındadır. |
| K6 | Vektör biçimi | İçeride kendi `Vector` türleri, Arrow ile yerleşim uyumlu. Sınırlarda (gem, Parquet, dışa aktarım) Arrow C Data Interface. | Gem'ler ve dış araçlar standart biçim görür; çekirdek Arrow kütüphanesine bağımlı kalmaz. |
| K7 | Dağıtım | Tek düğüm. WAL akışıyla replika Faz 7'de. Sharding kapsam dışı. | Dağıtık transaction karmaşıklığı yok. |
| K8 | GUI ve kullandıkça öde servis | İkisi de 1.0 sonrasına. Çekirdekte şimdiden: sorgu başına kaynak ölçümü, `sys` şeması, yönetim HTTP API'si, veritabanı başına kota. | Servis ve GUI çekirdeğe sonradan yama gerektirmez. |
| K9 | Lisans | Sunucu çekirdeği ve resmî gem'ler AGPL-3.0. Sürücüler, istemci SDK'ları, gem arayüzü ve gem SDK'sı Apache-2.0. Kontrol düzlemi kapalı kaynak. | Kendi sunucusuna kuran kullanıcı etkilenmez. Columnite'ı değiştirip servis olarak sunan değişikliğini yayımlar. Kapalı kaynak uygulamaya gömmek ticari lisans ister. |
| K10 | Nesne depolama | S3 uyumlu API üzerinden AWS S3, Cloudflare R2 ve Google Cloud Storage desteklenir. Üç kullanım: dış dosyalar, yedek ve WAL arşivi, soğuk katman. Azure Blob Storage 1.0 sonrasında. | Sıcak veri ve WAL yerelde kalır. S3 istemcisi elle yazılır, çünkü hazır kütüphaneler tokio'ya bağlıdır. |

K1'in modeli Spanner'ın PostgreSQL arayüzüdür. Google'ın belgesi bu arayüzün PostgreSQL uyumlu şema, tip, sorgu ve istemciler sunduğunu, ama PostgreSQL'in bütün özelliklerini desteklemediğini ve mevcut bir uygulamayı taşımanın büyük olasılıkla yeniden çalışma gerektirdiğini açıkça söyler ([Spanner PostgreSQL interface](https://docs.cloud.google.com/spanner/docs/postgresql-interface)). Bu proje aynı sözü verir: sürücün çalışır, uygulaman taşınmaz.

K4, araştırma sekmesindeki "prototipte DataFusion" önerisinin yerini alır. Gerekçe: birebir uyum hedefi kalkınca yazılması gereken SQL yüzeyi daraldı; iki ayrı yürütücünün aynı sorguya farklı sonuç verme riski ise kaldırılması en pahalı hata sınıfıdır.

## Depo ve crate düzeni

Depo tek bir Cargo workspace'tir. Crate'ler beş katmana ayrılır ve bir crate yalnızca kendi katmanındaki veya altındaki crate'lere bağımlı olabilir; bu kural CI'da otomatik denetlenir.

```mermaid
---
title: "Bağımlılık yalnızca aşağı akar: beş katman, 26 crate"
---
flowchart TB
    L4["<b>L4 · Uçlar</b> — istemciye açılan yüzler<br/>pgwire · http · embedded · server"]
    L3["<b>L3 · Oturum ve gem</b> — oturum durumu, plan önbelleği, gem kaydı<br/>session · gem-api · gem-host"]
    L2["<b>L2 · Sorgu</b> — SQL metninden sonuca<br/>parser · plan · binder · optimizer · functions · exec"]
    L1["<b>L1 · Depolama</b> — kalıcı veri ve transaction<br/>buffer · wal · btree · encoding · hot · cold · txn · storage · catalog"]
    L0["<b>L0 · Temel</b> — sistem çağrısı, saat ve rastgelelik yalnızca sys içinde<br/>crc32c · base · sys · types"]
    L4 --> L3 --> L2 --> L1 --> L0
    style L0 fill:#e3eefb,stroke:#2a74d5
```

En alttaki vurgulu katman projenin test edilebilirliğini taşır: işletim sistemine dokunan her şey `columnite-sys` arkasındadır ve simülasyonda sahte uygulamayla değiştirilir.

```
/
├─ Cargo.toml              # workspace, ortak lint ve derleme profilleri
├─ rust-toolchain.toml     # sabitlenmiş derleyici sürümü
├─ deny.toml               # lisans ve güvenlik politikası (cargo-deny)
├─ crates/                 # 26 çekirdek crate (aşağıdaki tablo)
├─ gems/                   # analytics, agent, vector, realtime, search
├─ testing/
│  ├─ sim/                 # deterministik simülasyon koşucusu ve denetleyiciler
│  ├─ sqltest/             # sqllogictest ve diferansiyel koşucu
│  ├─ bench/               # TPC-C, ClickBench, CH-benCHmark, YCSB sürücüleri
│  └─ fuzz/                # cargo-fuzz hedefleri
├─ tools/columnitectl/            # yönetim aracı: check, dump, backup, gem
├─ xtask/                  # katman denetimi, lint, sürüm işleri
└─ docs/
   ├─ adr/                 # mimari karar kayıtları
   ├─ format/              # sayfa, WAL, soğuk blok, manifest biçim belgeleri
   └─ sql/                 # lehçe başvurusu ve Postgres'ten farklar
```

| Crate | Katman | Sorumluluk | Bağımlı olabildiği |
| --- | --- | --- | --- |
| `columnite-crc32c` | K0 | CPU komutlarıyla CRC32C sağlaması ve yazılım yedeği. `unsafe` gerektirdiği için ayrıdır ([ADR 0019](../../adr/0019-hardware-crc32c.md)). | yok |
| `columnite-base` | K0 | Kimlik türleri (`TableId`, `RowId`, `Lsn`, `TxnId`, `Ts`), hata iskeleti, yapılandırma, bellek bütçesi, metrik sayaçları; crc32c'yi yeniden dışa aktarır. I/O yapmaz. | crc32c |
| `columnite-sys` | K0 | `Clock`, `Rng`, `Disk`, `Net`, `Executor` arayüzleri; `uring` ve `sim` arka uçları. Sistem çağrısı yapabilen tek crate. Nesne depolama arayüzü ve S3 uyumlu istemci de buradadır. | base |
| `columnite-types` | K0 | SQL tipleri, `Datum`, `Vector`, şema, sıralanabilir anahtar kodlaması | base |
| `columnite-buffer` | K1 | Sayfa havuzu, optimistic latch, tahliye, okuma-önü, mantıksal-fiziksel sayfa eşlemesi | base, sys |
| `columnite-wal` | K1 | Log kaydı biçimi, grup commit, segmentler, checkpoint kaydı | base, sys |
| `columnite-btree` | K1 | B+ağacı, optimistic lock coupling, aralık taraması | buffer, wal, types |
| `columnite-encoding` | K1 | Kolon kodlamaları ve SIMD çözücüler | types |
| `columnite-hot` | K1 | PAX düzenli sıcak satır sayfaları, taşma sayfaları | buffer, wal, types |
| `columnite-cold` | K1 | Değişmez kolon blokları, zone map, silme bitmap'i | sys, encoding, types |
| `columnite-txn` | K1 | Zaman damgaları, sürüm zincirleri, görünürlük, commit, GC, kilit beklemesi | wal, types |
| `columnite-storage` | K1 | Tablo arayüzü: satır kimliği ağacı, sıcak ve soğuk depo, indeksler, dondurucu, kurtarma ve checkpoint yönetimi | btree, hot, cold, txn |
| `columnite-catalog` | K1 | Şema nesneleri, sistem tabloları, transaction'lı DDL | storage |
| `columnite-parser` | K2 | sqlparser-rs sarmalayıcısı ve lehçe süzgeci | base |
| `columnite-plan` | K2 | Mantıksal plan, fiziksel plan ve ifade ara gösterimi | types |
| `columnite-binder` | K2 | Ad çözümleme, tip denetimi | parser, plan, catalog |
| `columnite-optimizer` | K2 | Yeniden yazım kuralları, maliyet modeli, join sıralama, istatistik | plan, catalog |
| `columnite-functions` | K2 | Yerleşik skaler ve toplama fonksiyonları; fonksiyon kayıt defteri | types |
| `columnite-exec` | K2 | OLTP hızlı yolu, vektörize operatörler, pipeline'lar, morsel zamanlayıcı | plan, functions, storage, sys |
| `columnite-session` | K3 | Oturum, hazır ifadeler, plan önbelleği, transaction denetimi, ayarlar, yetki | binder, optimizer, exec |
| `columnite-gem-api` | K3 | Gem arayüzü: Rust trait'leri, C ABI başlığı, WIT tanımı. Semver ile sürümlenir. Apache-2.0 lisanslıdır ve kendi kendine yeter. | yok (çekirdek crate'lere bağımlı olamaz) |
| `columnite-gem-host` | K3 | Gem kayıt defteri, yükleyici, Wasmtime, yetki denetimi | gem-api, session, types, plan |
| `columnite-pgwire` | K4 | Protokol v3, TLS, SCRAM, tip OID eşlemesi, COPY | session |
| `columnite-http` | K4 | Yönetim API'si, metrik ve sağlık uçları; ileride WebSocket | session, gem-host |
| `columnite-embedded` | K4 | Süreç içi kütüphane yüzü | session, gem-host |
| `columnite-server` | K4 | Çalıştırılabilir ikili: yapılandırma, başlatma, kurtarma sırası, sinyaller | hepsi |

Dış bağımlılıklar bilinçli olarak azdır: sqlparser-rs (ayrıştırma), rustls (TLS), wasmtime (gem sandbox'ı), io-uring (çekirdek arayüzü), bir bellek ayırıcı ve analytics gem'inde parquet. Protokol katmanı elle yazılır, çünkü hazır pgwire crate'i tokio'ya bağlıdır ve K5 ile çelişir.

## Çalışma zamanı ve eşzamanlılık modeli

Sunucu tek süreçtir ve çekirdek sayısı kadar işçi iş parçacığı çalıştırır; bağlantı başına süreç veya iş parçacığı yoktur.

**İşçiler.** Her işçi bir çekirdeğe sabitlenir ve kendi io\_uring halkasına, yerel görev kuyruğuna ve hizalı tampon havuzuna sahiptir. İşçi sayısı varsayılan olarak cgroup'un izin verdiği çekirdek sayısıdır.

**İki tür iş vardır.**

| İş türü | Örnek | Zamanlama |
| --- | --- | --- |
| Bağlantı görevi (async) | Protokol okuma/yazma, OLTP sorgusu, commit beklemesi | Bağlantının atandığı işçide kalır, başka çekirdeğe taşınmaz |
| Morsel işi | Analitik pipeline'ın bir veri parçası, dondurma, checkpoint, GC, istatistik | Paylaşımlı kuyruk; boşta kalan işçi iş çalar |

**Öncelik.** İşçi her turda önce bağlantı görevlerini, sonra morsel işlerini çalıştırır. Bir morsel yaklaşık bir milisaniyelik iş olacak şekilde boyutlandırılır; böylece analitik sorgu koşarken bir OLTP isteğinin bekleme süresi bir morsel ile sınırlı kalır. Uzun süren sorguların önceliği çalıştıkça düşer. Arka plan işleri en düşük önceliktedir ve ayrı iş parçacığı kullanmaz.

**Senkron hesaplama, asenkron I/O.** Operatörlerin hesaplama kodu senkrondur ve I/O yapmaz. Disk ve ağ erişimi yalnızca üç yerde olur ve async'tir: pipeline kaynağı (tarama), pipeline hedefi (yazma, istemciye gönderme) ve indeks araması. Bloklayan sistem çağrısı hiçbir yerde yoktur.

**Sayfa eşzamanlılığı.** Okuyucular sayfalara kilit almadan, sürüm sayacıyla doğrulayarak erişir (optimistic latch). Yazarlar sayfa başına kısa süreli özel latch alır. B+ağacında optimistic lock coupling kullanılır.

**Satır düzeyi çakışma.** Ayrı bir kilit tablosu yoktur. Bir satırın sürüm zincirinin başındaki commit edilmemiş sürüm, o satırın yazma kilididir. İkinci yazar o transaction'ın bitmesini bekler; bekleme grafiğinde döngü oluşursa en genç transaction iptal edilir.

**Simülasyon.** `sim` arka ucunda aynı kod tek iş parçacığında, tohumlanmış bir zamanlayıcıyla çalışır; görevlerin sırası, I/O tamamlanma zamanları ve arızalar tohumdan türetilir. Gerçek çok iş parçacıklı yarışlar bu yöntemle yakalanmaz; latch, kuyruk ve sayaç gibi ilkel yapılar ayrıca shuttle ve loom ile sınanır.

```rust
// columnite-sys: çekirdeğin dış dünyayı gördüğü tek yüzey (özet)
pub trait Disk {
    async fn open(&self, path: &Path, opts: OpenOptions) -> Result<FileId>;
    async fn read_at(&self, f: FileId, off: u64, buf: AlignedBuf) -> (Result<usize>, AlignedBuf);
    async fn write_at(&self, f: FileId, off: u64, buf: AlignedBuf) -> (Result<usize>, AlignedBuf);
    async fn fsync(&self, f: FileId) -> Result<()>;
    async fn allocate(&self, f: FileId, off: u64, len: u64) -> Result<()>;
}
pub trait Clock { fn now(&self) -> Instant; fn sleep(&self, d: Duration) -> Sleep; }
pub trait Rng   { fn next_u64(&self) -> u64; }
pub trait Executor {
    fn spawn_local(&self, task: LocalTask);          // bağlantı görevi
    fn spawn_morsel(&self, job: MorselJob, prio: Priority); // paylaşımlı, çalınabilir
}
```

## Disk düzeni ve kalıcı biçimler

Diske yazılan dört biçim vardır: manifest, WAL, sayfa dosyası ve soğuk blok. Her biri sürüm numarası ve sağlama taşır; aşağıdaki boyutlar başlangıç değerleridir ve Faz 1 ölçümleriyle kesinleşir.

```
data/
├─ MANIFEST.a, MANIFEST.b   # biçim sürümü, küme kimliği, son checkpoint LSN'i; dönüşümlü iki kopya
├─ wal/
│  └─ 0000000000000001.wal  # 64 MiB, önceden ayrılmış segmentler
├─ pages/
│  └─ main.db               # 16 KiB sayfalar: sıcak satır sayfaları, B+ağaçları, eşleme ağacı
├─ cold/
│  └─ <tablo>/<blok>.col    # değişmez kolon blokları
├─ tmp/                     # sorgu taşma dosyaları; açılışta silinir
└─ gems/                    # kurulu WASM ve yerel gem'ler
```

**Sayfa başlığı (32 bayt, bütün sayfa türlerinde ortak)**

| Alan | Boyut | Anlam |
| --- | --- | --- |
| `checksum` | 4 | Sayfanın geri kalanının CRC32C değeri |
| `type` | 1 | Sıcak satır, B+ağacı iç, B+ağacı yaprak, taşma, eşleme, boş |
| `flags` | 1 | Sayfa türüne özgü bayraklar |
| `format` | 2 | Sayfa biçim sürümü |
| `page_lsn` | 8 | Bu sayfayı son değiştiren WAL kaydının LSN'i |
| `page_id` | 8 | Mantıksal sayfa kimliği |
| `owner` | 4 | Sayfanın ait olduğu tablo veya indeks |
| `count` | 2 | Satır veya anahtar sayısı |
| `free` | 2 | Boş alanın başlangıç ofseti |

**Yarım yazma koruması.** 16 KiB sayfa, 4 KiB sektörlü aygıtta atomik yazılmaz. Bu yüzden bir sayfa, checkpoint'ten sonraki ilk değişikliğinde WAL'a tam görüntüsüyle yazılır; kurtarma bozuk sayfayı bu görüntüden onarır.

**Mantıksal ve fiziksel sayfa kimliği.** Motorun geri kalanı yalnızca mantıksal sayfa kimliği görür. Dosyadaki konumu bir eşleme ağacı tutar. Bu dolaylama Faz 1'de kurulur, çünkü Faz 6'daki copy-on-write branch tam olarak bu ağacın kopyalanmasıdır.

**WAL kaydı**

| Alan | Boyut | Anlam |
| --- | --- | --- |
| `len` | 4 | Kayıt uzunluğu |
| `crc` | 4 | Başlık ve gövdenin CRC32C değeri |
| `txn` | 8 | Transaction kimliği; sistem kayıtlarında 0 |
| `prev` | 8 | Aynı transaction'ın önceki kaydının LSN'i (geri alma zinciri) |
| `rm` | 1 | Kaynak yöneticisi: sayfa, B+ağacı, sıcak depo, soğuk depo, transaction, katalog |
| `kind` | 1 | Kaynak yöneticisine özgü işlem kodu |
| gövde | değişken | Yeniden yapma verisi ve gerekiyorsa geri alma verisi |

LSN, kaydın WAL içindeki bayt ofsetidir. Segmentler önceden ayrılır ve sıfırlanır; böylece commit sırasında dosya meta verisi değişmez ve fsync yalnızca veriyi yazar.

**Soğuk blok dosyası**

```
[başlık]    sihirli sayı, biçim sürümü, tablo, RowId aralığı, satır sayısı, şema sürümü
[kolonlar]  kolon başına kodlanmış veri; 1.024 satırlık mini vektörler hâlinde
[dizin]     kolon başına: ofset, kodlama, min, max, null sayısı, tahmini farklı değer sayısı
            mini vektör başına: ofset ve min/max (zone map)
[kuyruk]    dizin ofseti, dosyanın CRC32C değeri
```

Mini vektör düzeni iki işi birden görür: tarama 1.024'lük parçaları doğrudan vektörize operatörlere verir, nokta sorgu ise yalnızca ilgili mini vektörü çözer. Blok bir kez yazılır, fsync edilir ve bir daha değişmez.

**Biçim kuralı.** Dört biçimden birini değiştiren her PR, `docs/format/` altındaki belgeyi günceller, sürüm numarasını artırır ve eski sürümü okuyan bir geçiş testi ekler.

## Depolama motoru

Bir tablo dört parçadan oluşur: satır kimliği ağacı, sıcak satır sayfaları, soğuk kolon blokları ve ikincil indeksler. `columnite-storage` bunları tek bir tablo arayüzünün arkasında birleştirir.

**Satır kimliği (RowId).** Her satır, tablo içinde tekdüze artan 64 bitlik bir kimlik alır. Kimlik satırın ömrü boyunca sabittir ve fiziksel konum içermez. Yeni kimlik yeni veri demektir; bu, sıcak ve soğuk ayrımını bedavaya verir.

**Satır kimliği ağacı.** Bir B+ağacı, kesintisiz RowId aralıklarını ya bir sıcak sayfaya ya da bir soğuk bloğa eşler. Yaprak girdisi `(ilk RowId, satır sayısı, hedef)` üçlüsüdür; satırın hedef içindeki konumu `RowId - ilk RowId` farkıdır.

**Sıcak satır sayfası (PAX).** Sabit genişlikli kolonlar sayfa içinde kolon kolon dizilir; değişken uzunluklu değerler sayfanın sonundan büyüyen bir alanda durur. Böylece sayfa OLTP için satır deposu gibi tek okumada gelir, tarama içinse zaten kolon düzenindedir. Satır sayfa içinde yer değiştirmez; sığmayan değer taşma sayfasına gider. Sayfada satır başına transaction başlığı yoktur.

**Birincil anahtar.** Birincil anahtar, anahtarı RowId'ye eşleyen benzersiz bir ikincil indekstir. Nokta sorgu iki ağaç gezer: anahtar indeksi ve satır kimliği ağacı. Bu, Colibri tasarımının bilinen bedelidir; indeks yaprağına son görülen sayfa ipucu yazılarak ikinci gezinti çoğu durumda atlanır.

**İkincil indeksler.** B+ağacı, `(anahtar, RowId)` çiftlerini tutar. İndeks görünürlük bilgisi taşımaz; görünürlük tabloda denetlenir. Bir satırın indekslenmemiş kolonu güncellendiğinde hiçbir indeks değişmez, çünkü RowId sabittir.

**Dondurucu.** Arka plan işi olarak çalışır ve şu adımları izler:

1. Aday seç: belirli bir süredir değişmemiş ve üzerinde etkin sürüm bulunmayan ardışık sıcak sayfalar.
2. Satırları oku, kolon başına en iyi kodlamayı örnekleyerek seç, soğuk blok dosyasını yaz ve fsync et.
3. Tek bir WAL kaydıyla satır kimliği ağacındaki girdileri sıcak sayfalardan soğuk bloğa çevir.
4. Sıcak sayfaları serbest bırak.

Adım 3'ten önce çökülürse yarım blok dosyası açılışta silinir; adım 3'ten sonra çökülürse blok geçerlidir. Dondurma sırasında araya giren bir yazma, adayı iptal eder.

**Soğuk veride değişiklik.** Silme, blok için bellekte tutulan ve WAL'a yazılan bir silme bitmap'ine işlenir; bitmap checkpoint'te diske yazılır. Güncelleme, silme ile sıcak depoya yeni RowId'li eklemeden oluşur ve ilgili indeks girdileri yenilenir. Silinmiş satır oranı eşiği aşan bloklar yeniden yazılır.

**Kodlamalar.** Tam sayılar için frame-of-reference ile bit paketleme, delta ve RLE; düşük kardinaliteli kolonlar için sözlük; metin için sözlük ve FSST; kayan nokta için ALP. Hepsi mini vektör içinde rastgele erişime izin verir. Genel amaçlı sıkıştırma (ZSTD) yalnızca analytics gem'inin arşiv politikasında kullanılır.

**Tablo arayüzü (özet)**

```rust
pub trait Table {
    async fn insert(&self, tx: &Txn, rows: &RowBatch) -> Result<RowIdRange>;
    async fn update(&self, tx: &Txn, id: RowId, cols: &ColumnPatch) -> Result<()>;
    async fn delete(&self, tx: &Txn, id: RowId) -> Result<()>;
    async fn get(&self, tx: &Txn, id: RowId, proj: &Projection) -> Result<Option<Row>>;
    fn scan(&self, tx: &Txn, req: ScanRequest) -> ScanSource;   // morsel üreten kaynak
    fn index(&self, id: IndexId) -> &dyn Index;
}
pub struct ScanRequest {
    pub projection: Projection,
    pub filters: Vec<PushedFilter>,   // zone map ve kodlanmış veri üstünde uygulanır
    pub range: Option<RowIdRange>,
    pub order: ScanOrder,
}
```

## Nesne depolama

Columnite, S3 uyumlu nesne depolamayı üç iş için kullanır: dış dosyaları okuyup yazmak, yedek almak ve soğuk veriyi ucuz depolamaya taşımak. Sıcak veri ve WAL her zaman yerel diskte kalır.

| Kullanım | Ne yapar | Faz |
| --- | --- | --- |
| Dış dosyalar | Nesne depolamadaki Parquet, CSV ve JSON dosyalarını tablo fonksiyonu ve COPY ile okur ve yazar | 5 (analytics gem'i) |
| Yedek ve WAL arşivi | Temel yedek ve sürekli WAL arşivi; belirli ana geri dönüş | 7 |
| Soğuk katman | Tablo politikasıyla soğuk blokları nesne depolamaya taşır; yerel diskte önbellek tutar | 7 |

| Sağlayıcı | Bağlantı biçimi | Faz |
| --- | --- | --- |
| AWS S3 | S3 API | 5 |
| Cloudflare R2 | S3 API | 5 |
| Google Cloud Storage | S3 uyumluluk arayüzü, HMAC anahtarıyla | 5 |
| MinIO ve diğer S3 uyumlu depolar | S3 API; CI'daki test ortamı | 5 |
| Azure Blob Storage | Kendi API'si; ayrı arka uç gerekir | 1.0 sonrası |

```sql
-- söz dizimi taslağı
CREATE STORAGE arsiv TYPE s3
  ENDPOINT 'https://<hesap>.r2.cloudflarestorage.com'
  BUCKET 'columnite-cold'
  CREDENTIALS (access_key = '...', secret_key = '...');

SELECT count(*) FROM read_parquet('arsiv://olaylar/2027/*.parquet');
COPY (SELECT * FROM siparisler) TO 'arsiv://disa-aktarim/siparisler.parquet';
ALTER TABLE olaylar SET (cold_storage = 'arsiv', tier_after = '30 days');
```

**Tasarım kuralları**

1. **Arayüz.** `ObjectStore` arayüzü `columnite-sys` içindedir: aralık okuma, yazma, çok parçalı yükleme, silme, listeleme, üst veri sorgusu. İstemci elle yazılır (SigV4 imzalama, yeniden deneme); hazır `object_store` crate'i ve AWS SDK'sı tokio'ya bağlı olduğu için M9 kuralına uymaz.
2. **Kimlik bilgileri.** Anahtarlar katalogda şifreli saklanır ve hiçbir `sys` görünümünde gösterilmez. Bir depolama bağlantısını kullanmak rol bazlı yetki ister.
3. **Soğuk katmanda yazma sırası.** Blok önce yüklenir ve sağlaması doğrulanır; ancak ondan sonra tek bir WAL kaydıyla satır kimliği ağacı uzak bloğu gösterir. Yerel dondurmayla aynı kuraldır.
4. **Dizinler yerelde kalır.** Blok dizinleri ve zone map'ler yerel diskte tutulur. Budama uzak istek yapmadan çalışır; yalnızca gereken kolon parçaları aralık isteğiyle çekilir.
5. **Yerel önbellek.** Çekilen parçalar `cache/` dizininde, boyut sınırıyla tutulur ve en az kullanılan atılır. Bu, bellek bütçesinden ayrı bir disk bütçesidir.
6. **Silme.** Hiçbir anlık görüntünün veya branch'in göstermediği uzak blok, bekleme süresinden sonra silinir. Google Cloud Storage'ın S3 uyumlu arayüzü toplu silmeyi desteklemediği için silme orada tek tek yapılır.
7. **Hata davranışı.** Zaman aşımı ve kısıtlama yanıtlarında üstel beklemeyle yeniden denenir. Depolama erişilemezse yalnızca uzak bloklara dokunan sorgular hata alır; OLTP ve yerel veri etkilenmez.
8. **Maliyet.** Sağlayıcılar istek başına ücret aldığı için bloklar büyük tutulur ve küçük dosya üretilmez.
9. **Simülasyon.** `sim` arka ucunda bellek-içi bir nesne deposu vardır; gecikme, kısıtlama, yarım yükleme ve kayıp yanıt arızaları enjekte edilir.

Soğuk katmanın nesne depolamada durması, ileride yönetilen serviste hesaplama ile depolamayı ayırmanın ve boşta kapanan veritabanının ön koşuludur.

## Transaction, izolasyon ve kurtarma

Motor, sürümleri bellekte tutan çok sürümlü eşzamanlılık denetimi kullanır: sayfada her zaman en yeni değer durur, eski değerler transaction'ın geri alma tamponunda delta olarak yaşar.

**Zaman damgaları.** Tek bir 64 bitlik sayaç hem başlangıç hem commit damgası üretir. Commit edilmemiş bir sürüm, en üst biti 1 olan transaction kimliğiyle işaretlenir; böylece "commit edilmiş mi" sorusu tek karşılaştırmadır.

**Sürüm zinciri.** Bir satır güncellendiğinde eski değerlerin yalnızca değişen kolonları geri alma tamponuna kopyalanır ve yeni değer yerinde yazılır. Zincir en yeniden eskiye doğru gider. Sürümü olmayan satır (tablonun büyük çoğunluğu) hiçbir ek maliyet olmadan okunur; sayfa yuvasındaki tek bitlik bayrak okuyucuya zincire bakması gerekip gerekmediğini söyler.

**Okuma.** Okuyucu kendi anlık görüntü damgasından yeni olan deltaları geri uygulayarak göreceği sürümü kurar. Soğuk blokların sürümü yoktur; yalnızca zaman damgalı silme kayıtları denetlenir.

**İzolasyon düzeyleri**

| Düzey | Anlık görüntü | Yazma çakışmasında | Faz |
| --- | --- | --- | --- |
| READ COMMITTED (varsayılan) | İfade başına | Önceki yazarı bekler, sonra satırın güncel hâlini yeniden değerlendirir | 2 |
| REPEATABLE READ | Transaction başına (snapshot isolation) | Önceki yazar commit ederse 40001 hatası | 2 |
| SERIALIZABLE | Transaction başına, okuma-yazma bağımlılığı izlenir (SSI) | Tehlikeli yapı oluşursa 40001 hatası | 9 |

Varsayılanın READ COMMITTED olması bilinçlidir: Postgres ile aynı varsayılandır ve `UPDATE sayaç SET n = n + 1` gibi yaygın kalıplar yeniden deneme mantığı yazmadan çalışır.

**Commit sırası**

1. Commit damgası al.
2. Commit kaydını WAL tamponuna yaz.
3. Satır kilitlerini bırak (erken bırakma); bekleyen yazarlar ilerleyebilir.
4. Grup commit görevinin fsync'ini bekle.
5. Sürümleri commit damgasıyla işaretle ve istemciye onay gönder.

İstemci, fsync tamamlanmadan onay almaz. Adım 3 ile 4 arasında çökülürse kimseye onay verilmediği için tutarlılık bozulmaz.

**Çöp toplama.** En eski etkin anlık görüntüden eski sürümler serbest bırakılır. Sürüm belleğinin bütçesi vardır; uzun süren bir okuyucu bütçeyi tüketirse o okuyucu "anlık görüntü çok eski" hatasıyla iptal edilir, yazarlar durdurulmaz.

**DDL.** Katalog da çok sürümlüdür ve DDL transaction içinde çalışır. Kolon ekleme yalnızca meta veri değişikliğidir; soğuk bloklar yazıldıkları şema sürümünü taşır ve okuma sırasında güncel şemaya uyarlanır.

**Kurtarma.** Açılışta üç geçiş yapılır:

1. Analiz: son checkpoint'ten itibaren WAL taranır; yarım kalmış transaction'lar ve kirli sayfalar belirlenir.
2. Yeniden yapma: `page_lsn` değeri kaydın LSN'inden küçük olan her sayfaya kayıt yeniden uygulanır.
3. Geri alma: commit kaydı olmayan transaction'ların değişiklikleri `prev` zinciri izlenerek geri alınır ve her geri alma telafi kaydıyla loglanır.

Kurtarma bittiğinde bellekte hiç sürüm yoktur ve diskteki her değer commit edilmiştir.

**Checkpoint.** Bulanık çalışır: yazarları durdurmadan kirli sayfaları hız sınırıyla yazar, sonra checkpoint kaydını ve manifest'i günceller. Eski WAL segmentleri yeniden kullanılır. Kurtarma süresi checkpoint aralığıyla sınırlıdır; bu, ileride sıfıra ölçeklenen servisin soğuk başlangıç süresini belirler.

## Sorgu katmanı

Bir SQL ifadesi beş aşamadan geçer ve sonunda iki yürütme yolundan birine düşer; iki yol aynı plan gösterimini ve aynı fonksiyon çekirdeklerini kullanır.

1. **Ayrıştırma.** sqlparser-rs Postgres lehçesiyle sözdizimi ağacı üretir. Lehçe süzgeci, desteklenmeyen yapıları `0A000` hatasıyla ve ne desteklenmediğini söyleyen bir mesajla reddeder.
2. **Bağlama.** Adlar katalogdan çözülür, tipler denetlenir, örtük dönüşümler eklenir. Çıktı mantıksal plandır.
3. **Optimizasyon.** Kural tabanlı yeniden yazımlar, ardından maliyet tabanlı join sıralama.
4. **Fiziksel planlama.** Operatör seçimi (indeks araması ya da tarama, hash join ya da indeks join) ve yol seçimi.
5. **Yürütme.** OLTP hızlı yolu ya da vektörize pipeline'lar.

**Plan önbelleği.** Anahtar, normalleştirilmiş ifade metni ile katalog sürümüdür. Hazır ifadeler ve tekrarlanan sorgular 1–4. aşamaları atlar. OLTP gecikmesinin büyük kısmı burada kazanılır.

**Yol seçimi**

|  | OLTP hızlı yolu | Vektörize yol |
| --- | --- | --- |
| Seçilme ölçütü | Plan yalnızca indeks araması, kısa aralık taraması ve küçük sıralama içerir; tahmini satır sayısı eşiğin altındadır | Diğer bütün planlar |
| Çalıştığı yer | Bağlantının kendi görevinde, zamanlayıcıya uğramadan | Morsel işleri olarak bütün işçilerde |
| Veri birimi | Tek satır | 2.048 değerlik vektör |
| Bellek | Sorgu başına arena, yığın tahsisi hedefi sıfır | Sorgu başına rezervasyon, gerekirse diske taşma |

Tahmin yanlış çıkarsa hızlı yol satır eşiğini aşınca durur ve sorgu vektörize yolda yeniden başlatılır.

**Vektör modeli.** Bir vektör; değer dizisi, geçerlilik bitmap'i ve isteğe bağlı seçim vektöründen oluşur. Dört biçim vardır: düz, sabit, sözlük ve dizi görünümü (16 baytlık metin başlığı: uzunluk, önek, işaretçi). Sözlük biçimi soğuk bloktan çözülmeden gelir; filtre ve gruplama kodlar üstünde çalışır.

**Operatörler ve faz sırası**

| Operatör | Not | Faz |
| --- | --- | --- |
| İndeks araması, indeks join, iç içe döngü join | OLTP yolu | 2 |
| Tarama | Filtre itme, zone map budama, geç materyalizasyon | 3 |
| Filtre, projeksiyon | SIMD çekirdekler; AVX2, AVX-512 ve NEON çalışma anında seçilir | 3 |
| Hash toplama | İşçi başına ön toplama, sonra bölümlenmiş birleştirme | 3 |
| Hash join | Bölümlenmiş kurma, bloom filtresiyle erken eleme | 3 |
| Sıralama, Top-N, limit | Sıralı koşular ve birleştirme | 3 |
| Pencere fonksiyonları, küme işlemleri |  | 4 |
| Diske taşan toplama, join, sıralama | Bellek sınırı altında büyük sorgu | 4 |

**Pipeline'lar.** Fiziksel plan, pipeline kırıcılarda (hash tablosu kurma, sıralama) bölünür. Her pipeline bir kaynak, senkron operatör zinciri ve bir hedeften oluşur. Kaynak morsel üretir; zamanlayıcı morsel'leri işçilere dağıtır; paralellik derecesi plana gömülü değildir ve sorgu sürerken değişir.

**Optimizer**

- Yeniden yazımlar: sabit katlama, yüklem itme, kullanılmayan kolon budama, gereksiz join eleme, alt sorgu çözme (Faz 4).
- Join sıralama: 12 ilişkiye kadar dinamik programlama (DPhyp), üstünde açgözlü yöntem.
- İstatistik: soğuk bloklarda dondurma sırasında bedavaya toplanan min, max, null sayısı ve HyperLogLog; sıcak veride örnekleme; Faz 4'te histogram ve en sık değerler.
- Maliyet modeli tek sayıya iner: tahmini işlemci süresi. G/Ç ve bellek buna çevrilir.

**Tek fonksiyon çekirdeği.** Her yerleşik fonksiyon bir kez, tek değer üstünde tanımlanır. Bir makro bu tanımdan hem satır girişini hem vektör döngüsünü üretir. Taşma, null ve yuvarlama davranışı böylece iki yolda ayrışamaz.

```rust
// columnite-functions: tek tanım, iki giriş noktası
scalar_fn! {
    name: "add", args: (a: i64, b: i64) -> i64,
    null: propagate,
    body: a.checked_add(b).ok_or(SqlError::NumericOverflow)?
}
// üretilen: add_row(Datum, Datum) -> Result<Datum>
//           add_vec(&Vector, &Vector, &mut Vector, sel: &Selection) -> Result<()>
```

## Protokol ve SQL yüzeyi

Hedef, yaygın Postgres sürücülerinin değişiklik yapılmadan bağlanıp sorgu çalıştırmasıdır; Postgres için yazılmış bir uygulamanın değişmeden çalışması hedef değildir.

**Protokol kapsamı**

| Özellik | Durum | Faz |
| --- | --- | --- |
| Başlangıç, TLS (rustls), SCRAM-SHA-256 | Var | 2 |
| Basit sorgu ve genişletilmiş sorgu (Parse, Bind, Describe, Execute, Sync) | Var | 2 |
| Metin ve ikili değer biçimleri, portal ve satır sınırı | Var | 2 |
| İptal isteği, hata ve uyarı mesajları, SQLSTATE kodları | Var | 2 |
| COPY FROM / TO STDIN (metin, CSV) | Var | 2 |
| COPY ikili biçim | Var | 4 |
| Replikasyon protokolü, LISTEN/NOTIFY, büyük nesneler, fonksiyon çağrı protokolü | Yok | hedef değil |

Sunucu, sürücülerin ayrıştırdığı `server_version` değerini Postgres biçiminde bildirir ve kendi sürümünü ayrı bir parametrede verir. Hata kodları, anlamı örtüşen her durumda Postgres'in SQLSTATE kodlarıdır; sürücülerin yeniden deneme mantığı 40001 ve 40P01 kodlarına dayanır.

**Sınanan sürücüler.** psql ve libpq, pgx (Go), JDBC, tokio-postgres ve sqlx (Rust), psycopg 3 ve asyncpg (Python), node-postgres, Npgsql (.NET). Her biri için bağlanma, sorgu, hazır ifade, transaction ve COPY testleri CI'da koşar.

**Tipler**

| Grup | Tipler | Faz |
| --- | --- | --- |
| Sayısal | boolean, smallint, integer, bigint, real, double precision, numeric(38) | 1–2 |
| Metin ve ikili | text, varchar(n), bytea | 1–2 |
| Zaman | date, time, timestamp, timestamptz, interval | 2–3 |
| Diğer | uuid | 2 |
| Yarı yapılı | json, jsonb, diziler | 4 |
| Gem tipleri | vector(n), hll, tdigest | 5–6 |

Her tip Postgres'teki OID'sini kullanır; sürücüler tipleri tanımak için ek sorgu yapmak zorunda kalmaz.

**SQL kapsamı**

| Faz | Eklenen |
| --- | --- |
| 2 | CREATE/DROP TABLE ve INDEX, birincil anahtar, benzersiz, NOT NULL, varsayılan; INSERT, UPDATE, DELETE, SELECT; iç ve dış join; ORDER BY, LIMIT; temel toplamalar; BEGIN, COMMIT, ROLLBACK, SAVEPOINT; SET, SHOW; roller ve tablo düzeyi yetki |
| 3 | GROUP BY, HAVING, DISTINCT, korelasyonsuz alt sorgu, CTE, CASE, LIKE, düzenli ifade, tarih ve metin fonksiyonları, EXPLAIN |
| 4 | Pencere fonksiyonları, korelasyonlu alt sorgu, UNION/INTERSECT/EXCEPT, RETURNING, ON CONFLICT, görünümler, ALTER TABLE, yabancı anahtar, CHECK, JSON işleçleri, `information_schema` |
| 5 ve sonrası | Materialized view (analytics), CREATE BRANCH ve AS OF (agent), SUBSCRIBE ve CALL (realtime), özyinelemeli CTE, MERGE |

**Bilinçli olarak yok.** PL/pgSQL ve saklı yordam dilleri (yerine WASM gem'leri), Postgres eklentileri, tetikleyiciler (yerine değişiklik dinleyicisi), kalıtım, kural sistemi, özel işleç ve tip tanımlama, `pg_catalog`'un tamamı, advisory lock'lar.

**Katalog.** Sistemin kendi kataloğu `sys` şemasıdır: `sys.tables`, `sys.columns`, `sys.indexes`, `sys.sessions`, `sys.queries`, `sys.settings`, `sys.gems`, `sys.metering`. Standart `information_schema` görünümleri Faz 4'te gelir. `pg_catalog`'dan yalnızca sürücülerin bağlanırken sorguladığı küçük alt küme taklit edilir.

**Lehçe farkları belgesi.** `docs/sql/postgres-farklari.md`, Postgres'ten ayrışan her davranışı listeler ve diferansiyel testteki izinli farklar listesiyle aynı kaynaktan üretilir. Belgede olmayan fark hatadır.

## Bellek yönetimi

Sunucunun kullandığı belleğin tamamı tek bir `memory_limit` ayarına bağlıdır; ClickHouse'taki gibi ayrı ayrı ayarlanan önbellekler yoktur.

**Bütçe ağacı**

```
memory_limit                      # varsayılan: cgroup bellek sınırının %70'i
├─ buffer havuzu                  # esnek; boş kalan bütçeyi kullanır, baskıda küçülür
├─ sürüm deposu                   # MVCC delta'ları; üst sınırlı
├─ sorgu belleği                  # sorgu başına rezervasyon
│  ├─ sorgu A: hash tabloları, sıralama koşuları
│  └─ sorgu B ...
├─ meta veri önbellekleri         # plan önbelleği, soğuk blok dizinleri, katalog
├─ gem belleği                    # WASM doğrusal bellekleri, gem başına kota
└─ bağlantı tamponları            # bağlantı başına sabit, küçük
```

**Kurallar**

1. 64 KiB üstündeki her tahsis bir `MemoryReservation` üzerinden yapılır. Rezervasyon bırakıldığında (drop) bütçe otomatik geri verilir.
2. Operatör bellek isteyince üç sonuçtan biri olur: verilir; buffer havuzu taban değerine kadar küçültülerek verilir; reddedilir.
3. Reddedilen operatör diske taşar (Faz 4). Taşamıyorsa yalnızca o sorgu `53200` hatasıyla iptal edilir.
4. Toplam kullanım sınıra dayanırsa en büyük rezervasyonlu analitik sorgu iptal edilir. Kısa OLTP transaction'ları kurban seçilmez.
5. Muhasebe ile gerçek kullanım arasındaki fark bir metrik olarak yayımlanır. Sapma %10'u aşarsa bu bir hatadır.

**Tahsis stratejisi.** Yürütme durumu sorgu başına arena'lardan (bump allocator) ayrılır ve sorgu bitince topluca bırakılır. Uzun ömürlü yapılar genel ayırıcıyı kullanır. Sayfa çerçeveleri ve G/Ç tamponları açılışta değil, ihtiyaç oldukça ayrılır; böylece boşta bellek küçük kalır.

**Hedefler (ölçüm değil; Faz 1 ve 3 kapılarında ölçülür)**

| Durum | Hedef |
| --- | --- |
| Boş veritabanı, bağlantı yok | 50 MB altı |
| Çalışabildiği en küçük bütçe | 256 MB |
| Boşta bağlantı başına | 32 KiB altı |

```rust
pub struct MemoryBudget { /* ağaç düğümü: sınır, kullanım, üst düğüm */ }
impl MemoryBudget {
    pub fn child(&self, name: &'static str, limit: Limit) -> MemoryBudget;
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryReservation, OutOfBudget>;
}
pub struct MemoryReservation { /* drop edildiğinde iade eder */ }
impl MemoryReservation {
    pub fn try_grow(&mut self, bytes: usize) -> Result<(), OutOfBudget>;
    pub fn shrink(&mut self, bytes: usize);
}
```

## Gem arayüzü ve ilk üç gem

Bir gem, çekirdeğe yalnızca `Registry` üzerinden yetenek ekler; çekirdeğin iç yapılarına doğrudan erişemez.

```rust
// columnite-gem-api (özet)
pub trait Gem: Send + Sync {
    fn manifest(&self) -> &GemManifest;   // ad, sürüm, api sürümü, istenen yetkiler
    fn register(&self, reg: &mut Registry) -> Result<()>;
    fn on_enable(&self, cx: &GemContext) -> Result<()> { Ok(()) }   // veritabanı başına
    fn on_disable(&self, cx: &GemContext) -> Result<()> { Ok(()) }
}

impl Registry {
    pub fn scalar_function(&mut self, def: ScalarFunctionDef);
    pub fn aggregate_function(&mut self, def: AggregateFunctionDef);
    pub fn table_function(&mut self, def: TableFunctionDef);
    pub fn data_type(&mut self, def: TypeDef);
    pub fn statement(&mut self, def: StatementDef);          // CREATE BRANCH gibi yeni ifadeler
    pub fn background_job(&mut self, def: JobDef);
    pub fn change_listener(&mut self, def: ListenerDef);     // commit edilmiş değişiklik akışı
    pub fn endpoint(&mut self, def: EndpointDef);            // HTTP veya WebSocket yolu
    pub fn index_method(&mut self, def: IndexMethodDef);     // yalnızca yerel ve derleme zamanı
    pub fn optimizer_rule(&mut self, def: RuleDef);          // yalnızca derleme zamanı
}
```

**Kademelere göre izinler**

| Kanca | Derleme zamanı | WASM | Yerel (C ABI) |
| --- | --- | --- | --- |
| Skaler, toplama, tablo fonksiyonu; veri tipi | Evet | Evet | Evet |
| Arka plan işi, değişiklik dinleyicisi, uç nokta | Evet | Evet, kotalı | Evet |
| Yeni SQL ifadesi | Evet | Hayır | Hayır |
| İndeks yöntemi | Evet | Hayır | Evet |
| Optimizer kuralı | Evet | Hayır | Hayır |

**Yaşam döngüsü.** `INSTALL GEM` gem'i sunucuya kurar ve yönetici yetkisi ister. `ENABLE GEM` onu bir veritabanında açar ve istediği yetkileri listeler; yetkiler onaylanmadan gem çalışmaz. Kurulu gem'ler `sys.gems` tablosunda görünür.

**Veri sınırı.** Gem ile çekirdek arasında veri Arrow batch'leri olarak geçer: yerel gem'lerde C Data Interface ile kopyasız, WASM gem'lerinde doğrusal belleğe tek kopya. Fonksiyonlar satır satır değil, batch başına bir kez çağrılır.

**WASM sınırları.** Dosya ve ağ erişimi varsayılan olarak yoktur. Her çağrının yakıt ve süre sınırı, her gem'in bellek kotası vardır. Sınırı aşan çağrı yalnızca kendi sorgusunu düşürür.

**Sürümleme.** `columnite-gem-api` semver izler. Sunucu, arayüzün güncel ve bir önceki ana sürümünü destekler. WASM arayüzü bir WIT dünyası olarak yayımlanır; yerel arayüz bir C başlık dosyasıdır ve 1.0'da dondurulur.

### analytics gem'i (Faz 5)

Çekirdek zaten kolon deposunu ve vektörize motoru içerir; gem bunun üstüne analitik ürün özelliklerini ekler.

| Özellik | İçerik |
| --- | --- |
| Yaklaşık toplamalar | Farklı değer sayısı (HyperLogLog), yüzdelikler (t-digest), en sık k değer; ara durumları saklanabilir tipler olarak |
| Zaman serisi yardımcıları | `time_bucket`, boşluk doldurma, `first` / `last`, hareketli pencere kısayolları |
| Artımlı materialized view | Önce yalnızca ekleme alan tablolarda toplama; sonra güncelleme ve silme için delta bakımı |
| Dosya biçimleri | Parquet okuma ve yazma (tablo fonksiyonu ve COPY biçimi), CSV ve JSON şema çıkarımı; S3, R2 ve Google Cloud Storage üzerindeki dosyalar tanımlı depolama bağlantılarıyla, HTTP kaynakları ağ yetkisiyle |
| Yaşam döngüsü politikaları | Satır yaşlandırma (TTL), eski blokları ZSTD ile arşivleme |
| Örnekleme | `TABLESAMPLE` ve örnek üstünden yaklaşık sorgu |
| ClickHouse takma adları | `uniq`, `quantile`, `toStartOfHour` gibi sık kullanılan fonksiyon adları; mevcut sorguların taşınmasını kolaylaştırır |

### agent gem'i (Faz 6)

| Özellik | İçerik |
| --- | --- |
| Branch | `CREATE BRANCH ad FROM main [AS OF zaman]`; sayfa eşleme ağacının copy-on-write kopyası, soğuk bloklar referans sayımıyla paylaşılır |
| Zaman yolculuğu | `SELECT ... AS OF zaman`; saklama penceresi ayarlanabilir |
| Karşılaştırma ve birleştirme | İki branch arasında şema ve veri farkı; çakışma yoksa birleştirme |
| MCP uç noktası | Şemaları listele, tabloyu tarif et, sorgu çalıştır, planı açıkla, branch oluştur ve karşılaştır; varsayılan salt okunur |
| LLM'e uygun şema özeti | Kolon açıklamaları, örnek değerler, kardinalite ve ilişkiler tek çağrıda |
| Korkuluklar | Rol başına satır, süre ve bayt bütçesi; çalıştırmadan maliyet tahmini; yazmaları geçici branch'te deneyip farkı gösteren kuru çalıştırma |
| Tekrar önbelleği | Aynı anlık görüntüde tekrarlanan sorgu ve alt planların sonucunu paylaşır |
| Denetim günlüğü | Agent kimliği, çağrılan araç, etkilenen satır sayısı |

vector gem'i agent ile aynı fazda gelir, çünkü agent belleği vektör araması ister: `vector(n)` tipi, SIMD uzaklık fonksiyonları, HNSW indeksi, filtreli arama ve RaBitQ kuantizasyonu. HNSW, yerel indeks arayüzünün ilk kullanıcısıdır.

### realtime gem'i (Faz 8)

| Özellik | İçerik |
| --- | --- |
| Abonelik | `SUBSCRIBE TO <sorgu>`: ilk sonuç ve ardından her commit'te artımlı farklar; önce tek tablo filtre ve projeksiyon, sonra join |
| Reducer | Veritabanı içinde, transaction olarak çalışan WASM yordamı; `CALL` ile veya zamanlayıcıyla (tick) tetiklenir |
| Bellek-içi tablolar | Tablo başına dayanıklılık seçeneği: `wal`, `async`, `none` |
| Uzamsal indeks | Izgara ve R-ağacı; "yakınımdaki varlıklar" aboneliği |
| İstemci SDK'ları | TypeScript, Rust, C# (Unity); tablo ve reducer tiplerinden kod üretimi |
| Bağlantı | WebSocket, ikili çerçeve, kimlik belirteci, geri basınç ve yeniden bağlanmada kaldığı yerden devam |

## Gözlemlenebilirlik, yönetim ve servis hazırlığı

GUI ve kullandıkça öde servis 1.0 sonrasına bırakılır, ama ikisinin dayanacağı dört sözleşme çekirdekle birlikte yazılır: wire protokolü, `sys` şeması, yönetim HTTP API'si ve JSON biçimli sorgu planı.

**Şimdiden yapılacaklar ve fazları**

| Hazırlık | Ne işe yarayacak | Faz |
| --- | --- | --- |
| Sorgu başına kaynak sayaçları: işlemci süresi, okunan ve yazılan satır, taranan bayt (sıcak ve soğuk ayrı), WAL baytı, G/Ç sayısı, tepe bellek | Faturalama birimi; yavaş sorgu teşhisi | 3 |
| `sys.queries`, `sys.sessions`, `sys.tables` (boyut, satır, sıcak/soğuk oranı), `sys.metering` | GUI'nin veri kaynağı | 4 |
| `EXPLAIN (ANALYZE, FORMAT JSON)`, kararlı şemayla | GUI'de plan görselleştirme; agent'in maliyet tahmini | 4 |
| Prometheus metrik ucu, JSON yapılandırılmış günlük, yavaş sorgu günlüğü | İşletim | 4 |
| Yönetim HTTP API'si `/v1`: sağlık, yapılandırma, oturum listeleme ve sonlandırma, yedek başlatma, gem kurma, branch işlemleri | Kontrol düzleminin konuşacağı yüz | 7 |
| Sunucu başına çok veritabanı ve kaynak grupları: işlemci ağırlığı, bellek payı, depolama ve bağlantı sınırı | Çok kiracılı servis | 7 |
| Nesne depolamaya WAL arşivi ve temel yedek; belirli ana geri dönüş | Servisin dayanıklılık sözü | 7 |
| Hızlı açılış ve temiz kapanış | Sıfıra ölçekleme: boşta kapat, bağlantıda aç | 7 |

**Mimarinin servise uygun tarafları.** Soğuk bloklar değişmez dosyalardır; nesne depolamaya katmanlamak için yeniden tasarım gerekmez. Branch, sayfa eşleme ağacının kopyasıdır; kiracı başına geliştirme ortamı neredeyse bedavadır. Tek bellek bütçesi, bir kiracıya verilen kaynağın kesin sınırını oluşturur.

**Ayrı depolar.** GUI ve kontrol düzlemi çekirdek deposuna girmez. Yalnızca yukarıdaki dört sözleşmeyi kullanırlar; çekirdeğin iç API'sine bağlanan bir GUI, çekirdeğin her değişikliğinde kırılır.

**Lisans modeli (K9).** Sunucu AGPL-3.0, çevresi Apache-2.0, kontrol düzlemi kapalı kaynaktır. Amaç: herkes Columnite'ı Postgres gibi indirip kurabilsin, uygulamalar ve gem'ler lisans kaygısı olmadan bağlanabilsin, yönetilen servisin farkı kontrol düzleminde kalsın.

| Bileşen | Lisans | Yeri |
| --- | --- | --- |
| Sunucu çekirdeği (`columnite-gem-api` dışındaki 25 crate) ve resmî gem'ler | AGPL-3.0 | `crates/`, `gems/` |
| Gem arayüzü ve gem SDK'sı | Apache-2.0 | `crates/gem-api/`, `sdk/gem/` |
| Sürücüler ve istemci SDK'ları (realtime istemcileri dahil) | Apache-2.0 | Ayrı depolar |
| Protokol, biçim ve SQL belgeleri | Apache-2.0 | `docs/` |
| Üçüncü taraf gem'ler | Yazarının seçimi | Yazarının deposu |
| Kontrol düzlemi ve faturalama | Kapalı kaynak | Ayrı, özel depo |

Bu modelin kod tabanına getirdiği kurallar:

1. `columnite-gem-api` hiçbir çekirdek crate'e bağımlı olamaz. Kendi kararlı tiplerini ve Arrow C Data Interface yapılarını tanımlar; çekirdek tiplere çeviri `columnite-gem-host` içinde yapılır. Aksi hâlde Apache lisanslı gem'ler AGPL koda bağlanmış olur. `xtask check-layers` bunu denetler.
2. Lisans dosyasına, gem arayüzü üzerinden çalışan gem'lerin türev iş sayılmadığını söyleyen açık bir istisna eklenir.
3. Her kaynak dosya SPDX lisans başlığı taşır; CI başlığı eksik dosyayı reddeder.
4. `cargo-deny`, AGPL-3.0 ile bağdaşmayan lisanslı bağımlılıkları reddeder.
5. Dış katkılar, Apache Software Foundation'ın sözleşmesini temel alan bir katkı sözleşmesi (CLA) ister; PR'da bot denetler. CLA, gömülü kullanım için ticari lisans verebilmeyi mümkün kılar.
6. Ad ve logonun kullanım kuralları depoda yayımlanır; marka tescili proje gelir ürettiğinde yapılır.

Hukukçu incelemesi yapılmaz. AGPL-3.0 ve Apache-2.0 metinleri değiştirilmeden kullanılır, CLA için Apache'nin bireysel katkı sözleşmesi şablon alınır, gem istisnası proje tarafından kısa ve açık bir notla yazılır. Ticari lisans şablonu ilk talep geldiğinde hazırlanır.

## Mühendislik kuralları

Kuralların çoğu araçla zorlanır; araçla zorlanamayan kural incelemede aranır. Bir kuralı çiğnemek gerekiyorsa kural bir ADR ile değiştirilir, sessizce delinmez.

### Mimari kuralları

| No | Kural | Nasıl zorlanır |
| --- | --- | --- |
| M1 | Bağımlılık yalnızca aynı veya alt katmana gider. | `xtask check-layers`, CI |
| M2 | Sistem çağrısı, saat, rastgelelik, iş parçacığı ve uyku yalnızca `columnite-sys` içinde kullanılır. | clippy `disallowed_methods` ve `disallowed_types` |
| M3 | Operatörlerin hesaplama kodu G/Ç yapmaz; G/Ç yalnızca kaynak, hedef ve indeks araması aşamalarındadır. | Operatör trait'i senkron; inceleme |
| M4 | Her SQL fonksiyonunun tek tanımı vardır; satır ve vektör girişleri ondan üretilir. | `scalar_fn!` dışında kayıt kabul edilmez |
| M5 | Kalıcı her biçim sürüm numarası ve sağlama taşır, `docs/format/` altında belgelenir. | Biçim değişikliği geçiş testi olmadan birleşmez |
| M6 | 64 KiB üstü her tahsis `MemoryReservation` kullanır. | İnceleme; muhasebe sapması metriği |
| M7 | Global değişken durum yoktur; her şey `Engine` tutamacından ulaşılır. Aynı süreçte birden çok motor çalışabilir. | clippy; simülasyon aynı süreçte birden çok motor açar |
| M8 | Crate'lerin dışa açık yüzü küçüktür; varsayılan görünürlük `pub(crate)`. | `cargo public-api` farkı PR'da görünür |
| M9 | Çekirdek crate'lere tokio veya başka bir çalışma zamanı girmez. | `cargo-deny` yasak listesi |

### Kod kuralları

| No | Kural |
| --- | --- |
| C1 | `unsafe` yalnızca `columnite-sys`, `columnite-crc32c` ([ADR 0019](../../adr/0019-hardware-crc32c.md)), `columnite-buffer`, `columnite-encoding`, `columnite-exec` çekirdekleri ve `columnite-gem-host` içinde serbesttir. `unsafe` içermeyen her crate'in her hedefi (kütüphane, program, test, benchmark) `#![forbid(unsafe_code)]` taşır; `cargo xtask check-unsafe` bunu zorunlu kılar. |
| C2 | Her `unsafe` bloğunun üstünde neden güvenli olduğunu anlatan `// SAFETY:` yorumu ve onu Miri altında çalıştıran bir test bulunur. |
| C3 | Kullanıcı girdisinden veya ortamdan doğan her hata `Result` ile döner. Üretim kodunda `unwrap` ve `expect` yasaktır. |
| C4 | İç değişmezin ihlali `assert!` ile süreci durdurur (`panic = abort`). Bozuk durumla devam etmek veri kaybından kötüdür; kurtarma en çok sınanan yoldur. Pahalı denetimler `debug_assert!` olur. |
| C5 | Tamsayı taşma denetimi sürüm derlemesinde de açıktır. SQL aritmetiği `checked_*` kullanır ve taşmayı SQL hatasına çevirir. |
| C6 | Hata türleri crate başına bir enum'dur. SQLSTATE eşlemesi tek tabloda durur. Hata mesajı ne olduğunu ve kullanıcının ne yapabileceğini söyler. |
| C7 | Yeni dış bağımlılık bir ADR ister. Lisans ve güvenlik `cargo-deny` ile, tedarik zinciri `cargo-vet` ile denetlenir. |
| C8 | `rustfmt` ve `clippy -D warnings` zorunludur. Dışa açık her öğenin belge yorumu vardır. |
| C9 | Kod, yorum, commit mesajı ve belgeler İngilizcedir. |
| C10 | Sıcak yolda dinamik dağıtım (`dyn`) ve tahsis kullanılmaz; kullanılacaksa ölçümle gerekçelendirilir. |

### Test kuralları

| No | Kural |
| --- | --- |
| T1 | Her hata düzeltmesi, hatayı yeniden üreten bir testle birlikte gelir: simülasyon tohumu veya sqllogictest dosyası. |
| T2 | Simülasyonda hata bulan her tohum kalıcı regresyon listesine eklenir. |
| T3 | SQL sonuçları PostgreSQL ve DuckDB ile karşılaştırılır. Fark ya hatadır ya da lehçe farkları belgesinde yazılıdır. |
| T4 | Test edilemeyen kod birleşmez. Yeni bir modül önce test düzeneğiyle gelir. |
| T5 | Kararsız (flaky) test 24 saat içinde düzeltilir veya silinir; yok sayılmaz. |

### Performans kuralları

| No | Kural |
| --- | --- |
| P1 | Performans iddiası taşıyan her PR önce ve sonra ölçümünü içerir. |
| P2 | Gece benchmark'ında %5'i aşan gerileme, nedeni bulunana kadar ana dalı dondurur. |
| P3 | Yayımlanan her rakam raporlama kurallarına uyar: tek makine, tek metrik, aynı koşuda ölçülmüş taban, aynı dayanıklılık, varsayılan ayarlar. |
| P4 | Kaçırılan hedefler de yayımlanır. |

### Süreç kuralları

| No | Kural |
| --- | --- |
| S1 | Mimari kararlar `docs/adr/NNNN-baslik.md` olarak kaydedilir: bağlam, karar, seçenekler, sonuçlar. |
| S2 | Ana dal her zaman yeşildir. PR'lar küçüktür ve tek konuya odaklanır. |
| S3 | Her PR'ı yazarı dışında bir insan inceler. AI üretimi kod aynı kurala tabidir. |
| S4 | AI agent'leri PR açar, birleştiremez. Kalıcı biçime, `unsafe` koda veya transaction mantığına dokunan agent PR'ları farklı bakış açılarıyla iki bağımsız inceleme ister; incelemeler insan ya da AI olabilir. AI incelemeleri [ADR 0015](../../adr/0015-s4-independent-agent-reviews.md)'teki bağımsızlık ve kanıt kurallarına uyar; her bulguya bakımcı karar verir ve birleştirmeyi bakımcı yapar. |
| S5 | Bir agent'e görev verilmeden önce o modülün karşılaştırma ölçütü (model, diferansiyel test veya simülasyon denetleyicisi) hazır olmalıdır. Ölçütü olmayan modülde agent kodu kabul edilmez. |
| S6 | 1.0'a kadar disk biçimi kırılabilir, ama her kırılma dışa aktar ve geri yükle yolu ile gelir. 1.0'dan sonra yerinde yükseltme zorunludur. |
| S7 | Güvenlik açıkları özel kanaldan bildirilir (`SECURITY.md`); düzeltme yayımlanmadan ayrıntı açıklanmaz. |
| S8 | Faz kapısı geçilmeden sonraki fazın işi ana dala girmez. |

## Test ve doğrulama mimarisi

Doğruluk dokuz ayrı yöntemle sınanır; her yöntem diğerlerinin göremediği bir hata sınıfını yakalar.

| Yöntem | Araç | Yakaladığı hata sınıfı | Ne zaman koşar |
| --- | --- | --- | --- |
| Birim ve özellik tabanlı | cargo-nextest, proptest | Kodlama gidiş-dönüşü, anahtar sıralaması, aritmetik kenar durumları | Her PR |
| Model tabanlı | Bellek-içi başvuru modeli (`BTreeMap`, basit MVCC haritası) | Depolama ve transaction mantığı hataları | Her PR |
| Deterministik simülasyon | `testing/sim` | Çökme kurtarma, yarım ve kayıp yazma, disk dolması, işlem sıralaması hataları | Her PR 10 dakika; gece 8 saat |
| Eşzamanlılık | shuttle, loom | Latch, kuyruk ve sayaçlardaki gerçek yarışlar | Gece |
| Bellek güvenliği | Miri, AddressSanitizer | `unsafe` koddaki tanımsız davranış | Gece |
| SQL külliyatı | sqllogictest | SQL anlam hataları | Her PR |
| Diferansiyel | PostgreSQL 19 ve DuckDB karşılaştırması | Yanlış sonuç; iki yürütme yolunun ayrışması | Her PR (küçük küme); gece (tam) |
| Mantık hatası avı | SQLancer | Optimizer'ın sonucu değiştiren hataları | Gece, Faz 4'ten itibaren |
| Bulanık test | cargo-fuzz | Ayrıştırıcı, protokol çözücü, sayfa ve blok okuyucu, gem girdileri | Sürekli |

**Simülasyon nasıl çalışır.** Bir koşu tek bir tohumdan türetilir: iş yükü, görev sırası, G/Ç gecikmeleri ve arızalar. Simüle disk fsync semantiğini taklit eder: fsync edilmemiş yazma çökmede kaybolabilir, kısmen yazılabilir veya sırası değişebilir. Her adımdan sonra denetleyiciler çalışır.

| Denetleyici | Denetlediği |
| --- | --- |
| Dayanıklılık | Onaylanmış her commit, çökme ve kurtarmadan sonra okunabilir |
| Atomiklik | Onaylanmamış transaction'ın hiçbir parçası görünmez |
| İzolasyon | Geçmiş, seçilen izolasyon düzeyinin izin verdiği anomaliler dışında anomali içermez |
| Yapı değişmezleri | B+ağacı sırası ve dengesi, sayfa sağlamaları, boş alan muhasebesi, referans sayıları |
| Model eşdeğerliği | Motorun durumu başvuru modelin durumuna eşittir |
| Yol eşdeğerliği | Aynı sorgu OLTP yolunda ve vektörize yolda aynı sonucu verir |

**Arıza türleri.** Her G/Ç noktasında çökme, yarım sayfa yazımı, kayıp yazma, bit bozulması, fsync hatası, disk dolması, yavaş disk, bellek sınırına çarpma, bağlantı kopması.

**Başarısız koşu.** Tohum küçültülür (daha kısa iş yükü, daha az arıza), yeniden üretim komutuyla birlikte kaydedilir ve regresyon listesine girer.

**Performans testi.** Gece koşusunda TPC-C, ClickBench ve CH-benCHmark sabit makinede çalışır; sonuçlar depoya yazılır ve eğilim grafiği yayımlanır. PostgreSQL ve ClickHouse tabanları en geç 30 günde bir yeniden ölçülür.

**Açık doğrulama.** Ücretli güvenlik incelemesi veya tutarlılık denetimi yaptırılmaz. Yerine geçenler: protokol çözücü, kimlik doğrulama ve gem sandbox'ı için sürekli bulanık test; cargo-audit ile bağımlılık taraması; açık kaynak Jepsen çatısıyla yazılıp depoda yayımlanan replikasyon ve izolasyon testleri; SECURITY.md üzerinden açık bildirim kanalı. Test kodu ve sonuçları herkes yeniden koşabilir.
