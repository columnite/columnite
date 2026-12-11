# Rust ile Birleşik (HTAP) Veritabanı: Araştırma ve Mimari Tasarım

Dec 7, 2026 · @Hasan

## Özet

Postgres ile ClickHouse'u tek motorda birleştirmenin önünde teorik bir engel yok. Engel, iki sistemin zıt tasarım tercihleri ve bunları tek kod tabanında taşımanın mühendislik maliyeti.

- **Yapılabildiğinin kanıtı:** TU München'in Umbra motoru ve ticari türevi CedarDB, sıcak veriyi satır, soğuk veriyi sıkıştırılmış kolon olarak tutan tek bir depolama motoru kullanıyor. Kendi ölçümlerinde TPC-C'de Postgres'in yaklaşık 3 katı işlem yapıyor ve karma CH-benCHmark'ta her iki kategorinin uzman sistemlerini geçiyor ([Colibri, VLDB 2024](https://cedardb.com/blog/colibri/)).
- **Aynı fikrin Rust uygulaması var:** [pgrust](https://github.com/malisper/pgrust) Ekim 2026'da v0.4-beta'ya ulaştı: iş parçacığı modeli, vektörize ve JIT derleyen yürütücü, WAL'lı kolon tabloları. Lisansı AGPL-3.0, üretim hedefi 2027'nin ilk çeyreği.
- **Gerçekçi hedef:** Tek düğümde karma iş yükünde Postgres'i OLTP'de 1,3–3 kat, analitikte iki-üç basamak geçmek; tek düğüm ClickBench'te ClickHouse ile başa baş olmak. Aralık, bugün yayımlanmış CedarDB ve pgrust rakamlarından geliyor.
- **Gerçekçi olmayan hedef:** İlk sürümde her benchmark'ta ikisini birden geçmek, ClickHouse'un dağıtık ölçeğini ve Postgres'in 30 yıllık eklenti ekosistemini yakalamak.
- **Ürün farkı hızdan gelmeyecek:** "Rust ile yazılmış hızlı Postgres" 2027'de tek başına ayırt edici değil. Ayırt edici olan; küçük bellek ayak izi, sandbox'lı gem sistemi, gerçek zamanlı abonelikler ve agent'ler için anlık branch'in tek binary'de birleşmesi.
- **Bugünkü 8 GB sorunu ayarla çözülür:** ClickHouse'un bellek tüketimi büyük ölçüde varsayılan ayarlardan geliyor (mark cache üst sınırı tek başına 5 GB). 4–8 GB makineler için hazır ayar seti var ([Altinity KB](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/)).

Ayrıntılı tasarım ve uygulama planı: Kod mimarisi ve kurallar ve Faz planı.

## PostgreSQL'in mimari kısıtları

Postgres'in analitikte yavaş kalması ve yük altında bakım istemesi, onlarca yıl önce verilmiş birkaç tasarım kararından kaynaklanıyor. Hiçbiri eklentiyle tamamen giderilemiyor.

| Karar | Sonuç | Yeni motorda karşılığı |
| --- | --- | --- |
| Bağlantı başına bir işletim sistemi süreci | Çok sayıda bağlantı için havuzlayıcı (PgBouncer) gerekir; paralel sorgu süreçler arası paylaşımlı bellekle çalışır | Tek süreç, iş parçacığı havuzu, asenkron ağ |
| Güncelleme satırın tam kopyasını yazar (append-only MVCC) | Tek kolon değişse bile bütün satır kopyalanır; ölü sürümler canlı veriyle aynı sayfalarda kalır | Bellekte delta sürüm zinciri; tabloda yalnızca güncel sürüm |
| İkincil indeksler fiziksel satır adresini tutar | HOT olmayan her güncelleme tablodaki bütün indeksleri değiştirir | İndekslerde mantıksal satır kimliği |
| Ölü sürümleri arka plan süreci (vacuum) temizler | Varsayılan eşik tablonun %20'si; uzun transaction'lar temizliği bloklar; boşalan alan işletim sistemine dönmez | Sürümler ihtiyaç bitince bellekten düşer; vacuum yok |
| Satır satır yorumlayan yürütücü, satır bazlı heap | Tarama ve toplama sorgularında kolon motorlarının çok gerisinde kalır | Vektörize yürütme, soğuk veride kolon blokları |

Rakamlar Andy Pavlo ve Bohan Zhang'ın [MVCC incelemesinden](https://www.cs.cmu.edu/~pavlo/blog/2023/04/the-part-of-postgresql-we-hate-the-most.html). OtterTune müşterilerinde güncellemelerin yaklaşık %46'sı HOT optimizasyonundan yararlanıyor; yani yarıdan fazlası bütün indeksleri güncelliyor. Yazıdaki örnek tabloda 10 milyon canlı satıra karşı 40 milyon ölü satır, 50 GB'lık tablonun 40 GB'ını boşa harcıyor.

Postgres bu alanlarda ilerliyor ama temeli değiştirmiyor. 19 Kasım 2026'da çıkan [PostgreSQL 19](https://www.postgresql.org/about/news/postgresql-19-released-3449/), `REPACK (CONCURRENTLY)`, paralel autovacuum ve kendini ölçekleyen asenkron I/O getirdi; JIT ise [varsayılan olarak kapatıldı](https://getvoroa.com/blog/postgresql-19-whats-new/). Bunlar bloat'ı yönetmeyi kolaylaştırıyor, bloat'ın sebebini kaldırmıyor.

Korunması gereken taraf wire protokolü, SQL lehçesi ve sürücü/ORM ekosistemi. Yeni bir veritabanının benimsenmesini en çok bunlar belirliyor.

## ClickHouse'un mimari kısıtları ve bellek tüketimi

ClickHouse'un hızı, veriyi değişmez ve sıralı parçalar hâlinde yazmasından geliyor. Aynı karar transaction'ı, tekil güncellemeyi ve nokta sorguyu pahalı kılıyor.

| Karar | Sonuç |
| --- | --- |
| Her INSERT değişmez bir "part" oluşturur, arka planda birleştirilir | Küçük ve sık yazmalar part sayısını şişirir; önerilen yol toplu yazma (örneğin 20.000 satır) veya asenkron insert |
| Seyrek birincil indeks: 8.192 satırlık granül başına bir kayıt | Tek satır için en az bir granül okunur ve açılır; nokta sorgu B-ağacına göre pahalı |
| Klasik güncelleme mutation'dır, part'ı yeniden yazar | Atomik değil; eşzamanlı SELECT eski ve yeni veriyi karışık görebilir |
| Hafif güncelleme "patch part" yazar | SELECT'e yama uygulama maliyeti ekler; patch part'lar part limitine sayılır |
| Çok ifadeli ACID transaction yok | İfadeler genel olarak ACID değil; yeni insert'ler varsayılan ayarda fsync edilmez |
| Replikasyon nihai tutarlı | Yazdığını okuma garantisi uygulamaya kalır |

Kaynak: ClickHouse'un [VLDB 2024 makalesi](https://clickhouse.com/docs/academic_overview) ve [güncelleme dokümantasyonu](https://clickhouse.com/docs/concepts/features/operations/update/overview). Hafif güncellemeler 2026'da gelişmeye devam etti (26.8 LTS'te yeni disk biçimi), ama üretimde hâlâ keskin kenarları var. [Bir kullanıcı raporu](https://github.com/ClickHouse/ClickHouse/issues/116120), yamalı tabloda lazy materialization kapanınca yaklaşık 19 kat CPU artışı ölçtü.

**8 GB bellek varsayılan ayarın sonucu, mimari zorunluluk değil.** Varsayılanlar büyük sunucuları hedefliyor: mark cache üst sınırı tek başına 5 GB ve arka plan havuzları onlarca iş parçacığı açıyor ([özet](https://pulse.support/kb/clickhouse-low-memory-configuration)). [Resmî öneri](https://clickhouse.com/docs/guides/oss/best-practices/tips), 16 GB altı makinelerde mark cache'i düşürmek; 500 MB'a kadar iniyor. [Altinity'nin düşük bellek ayar seti](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/) 4–8 GB düğümler için kullanılmayan portları ve log tablolarını kapatıyor, mark cache'i 256 MB'a ve sunucu bellek oranını 0,75'e çekiyor.

Yeni motor için ders: bellek tek bir bütçe ayarından yönetilmeli ve motor birkaç yüz megabaytla da açılabilmeli.

## HTAP denemeleri ve pazarın 2025–2026 yönü

Büyük sağlayıcılar tek motor yerine "Postgres + ayrı analitik motor + aradaki replikasyon" paketine yöneldi. Tek motorlu, açık kaynak ve küçük makinede çalışan HTAP hâlâ sahipsiz.

| Yaklaşım | Örnekler | Bedeli |
| --- | --- | --- |
| Tek motor, hibrit depolama | [CedarDB](https://cedardb.com/blog/colibri/) (Umbra), SingleStore, [pgrust](https://github.com/malisper/pgrust) | En zor mühendislik; CedarDB kapalı kaynak |
| İki motor, yönetilen replikasyon | [ClickHouse Managed Postgres](https://clickhouse.com/blog/postgres-managed-by-clickhouse) + ClickPipes CDC + pg\_clickhouse; Databricks Lakebase (Neon); Snowflake Postgres + pg\_lake; TiDB (TiKV + TiFlash) | İki kopya veri, replikasyon gecikmesi, iki motorun bellek ve işletme yükü |
| Postgres içine analitik motor | pg\_duckdb, TimescaleDB hypercore, pg\_mooncake (ekip Databricks'e katıldı, proje durgun) | Postgres'in süreç modeli ve heap'i yerinde kalır |

Üçüncü satırın güncel durumu için: [Postgres analitik eklentileri karşılaştırması](https://clickhouse.com/resources/engineering/best-postgres-extensions-for-analytics-2026) ve [pg\_lake / pg\_duckdb özeti](https://hikmahtechnologies.com/blog/postgres-iceberg-pg-lake/).

Zhou Sun'ın Mayıs 2025 tarihli ["HTAP is Dead"](https://neon.com/blog/htap-is-dead) yazısı başarısızlığı dört nedene bağlıyor. Şirketler çekirdek OLTP veritabanını nadiren değiştirir. Çoğu iş yükü dağıtık OLTP gerektirmez. Bulut mimarisi nesne depolama üzerine paylaşımlı diske kaydı. OLTP ürün ekibinin, OLAP veri ekibinin sorumluluğunda ve yığını sadeleştirmenin ödülü yok.

Bu dört neden büyük kurumlar ve dağıtık sistemler için geçerli. Tek sunucuda birkaç veritabanı işleten küçük ekipte durum tersine: değiştirilecek yerleşik bir sistem yok, veri tek makineye sığıyor, OLTP ve analitik aynı kişinin işi. Projenin hedef kitlesi bu kesim olmalı.

ClickHouse'un kendi stratejisi de bunu doğruluyor: şirket 2026'da kendi Postgres servisini çıkardı ve ["OLTP için Postgres, OLAP için ClickHouse"](https://clickhouse.com/blog/ai-best-of-breed-data-stack) ikilisini savunuyor. Yani iki veritabanı vergisini kaldırmıyor, yönetilen hizmete çeviriyor.

## Akademik araştırmalardan tasarım dersleri

Son on yılın veritabanı araştırması, tek düğümlü hibrit bir motorun parçalarını ayrı ayrı çözmüş durumda; iş bunları tek sistemde birleştirmek.

| Bulgu | Kaynak | Tasarıma etkisi |
| --- | --- | --- |
| Sıcak veri sıkıştırılmamış satır bloklarında, soğuk veri büyük sıkıştırılmış kolon bloklarında tutulabilir. Satır kimliğine göre sıralı bir B+ağacı ikisini bağlar; soğuk satırı güncellemek silme + yeniden ekleme olur. | [Colibri, VLDB 2024](https://db.in.tum.de/~schmidt/papers/colibri.pdf) | Depolama motorunun ana şablonu |
| Değişken boyutlu sayfalı, düşük maliyetli bir buffer yöneticisi, bellekteki çalışma kümesi için bellek-içi sistem hızına yaklaşır. | [Umbra, CIDR 2020](https://vldb.org/cidrdb/2020/umbra-a-disk-based-system-with-in-memory-performance.html) | Kendi buffer yöneticini yaz |
| mmap, buffer havuzunun yerine kullanıldığında doğruluk ve performans sorunları çıkarır; birkaç sistem sonradan vazgeçmek zorunda kaldı. | [Crotty, Leis, Pavlo, CIDR 2022](https://db.cs.cmu.edu/mmap-cidr2022/) | mmap kullanma |
| Sorgu, küçük veri parçalarına (morsel) bölünüp iş parçacıklarına çalışma anında dağıtılır; paralellik derecesi sorgu sürerken değişebilir. 32 çekirdekte 30 katın üzerinde hızlanma. | [Morsel-driven parallelism, SIGMOD 2014](https://db.in.tum.de/~leis/papers/morsels.pdf) | Paralel yürütmenin zamanlayıcısı |
| Vektörize ve derlenmiş yürütme ikisi de verimli. Vektörizasyon önbellek ıskalarını daha iyi gizler; derleme daha az komut çalıştırır. Derlemenin bedeli gecikmedir. | [Kersten ve ark., VLDB 2018](https://ir.cwi.nl/pub/28470/28470.pdf); [Incremental Fusion](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/inkfuse.pdf) | Vektörize başla, JIT'i sonraya bırak |
| io\_uring'i eski arayüzlerin yerine körlemesine koymak az kazandırır; ona göre tasarlanmış I/O yolu performansı iki kattan fazla artırır. | [Jasny ve ark., PVLDB 19](https://arxiv.org/abs/2512.04859) | I/O katmanını baştan io\_uring'e göre kur |
| Agent'ler veriyle çalışırken çok sayıda, tekrarlı ve keşif amaçlı sorgu üretir ("agentic speculation"). | [CIDR 2026](https://vldb.org/cidrdb/2026/supporting-our-ai-overlords-redesigning-data-systems-to-be-agent-first.html) | Agent gem'inin gerekçesi |
| Postgres eklentileri veritabanının bütün durumunu değiştirebilir; izolasyon ve güvenlik sınırlıdır; eklentilerin %19'u Postgres kodunu kopyalar. | [Kim ve ark., PVLDB 18](https://www.vldb.org/pvldb/vol18/p1962-kim.pdf) | Gem sisteminde dar ve sürümlenmiş arayüz |

Colibri makalesinin ölçümleri: 64 istemcili TPC-C'de CedarDB, testteki en iyi rakip olan PostgreSQL'in yaklaşık üç katı işlem yaptı. Karma CH-benCHmark'ta hem işlemsel hem analitik rakiplerini kendi kategorilerinde 3 kattan fazla geçti. Test makinesi 1 TiB RAM ve sekiz NVMe SSD'li bir sunucu; küçük makinede aynı oranlar garanti değil.

## Rust ekosistemi: hazır alınacaklar ve yazılacaklar

"Sıfırdan" yazılması gereken kısım depolama motoru, transaction yöneticisi ve OLTP yürütme yolu. Geri kalanı için olgun Rust kütüphaneleri var ve bunları yeniden yazmak 2027 hedefini imkânsız kılar.

| Katman | Hazır seçenek | Karar |
| --- | --- | --- |
| SQL ayrıştırma | sqlparser-rs | Kullan |
| Analitik yürütme ve optimizer | [Apache DataFusion](https://spice.ai/learn/apache-datafusion) | Ürüne girmez; motor kendi vektörize yürütücüsünü yazar. DuckDB ve PostgreSQL test karşılaştırma ölçütü olur |
| Bellek-içi kolon biçimi | Apache Arrow | İçeride kendi vektör türleri; gem ve dışa aktarım sınırında Arrow |
| Dosya biçimleri | Parquet; izlenecekler Vortex ve Lance | analytics gem'inde içe ve dışa aktarım; soğuk bloklar için kendi biçim |
| Katalog ve prototip depolama | [fjall](https://github.com/fjall-rs/fjall), redb | Kullanılmaz; katalog motorun kendi tablolarında durur |
| Buffer yöneticisi, WAL, hibrit tablo deposu | Yok | Yaz; projenin özü burası |
| Tam metin arama | Tantivy | Kullan (search gem'i) |
| Postgres wire protokolü | pgwire | Kullanılmaz (tokio'ya bağlı); protokol elle yazılır |
| WASM çalışma zamanı | Wasmtime | Kullan (gem sandbox'ı) |
| Asenkron çalışma zamanı ve simülasyon | tokio, turmoil, madsim | Kullanılmaz; kendi ince çalışma zamanı ve simülasyon arka ucu |
| Doğrulama | Kani, proptest, cargo-fuzz, sqllogictest, SQLancer, shuttle, loom, Miri | Kullan |

**Yürütme motoru kararı.** Analitik yol için DataFusion kullanılmayacak; motor kendi vektörize yürütücüsünü yazacak. Yalnızca protokol uyumu hedeflendiği için yazılacak SQL yüzeyi daraldı. Tek yürütücü, OLTP ve analitik yolun aynı sorguya farklı sonuç verme riskini kaldırır, ikiliyi küçük tutar ve belleği tek bütçeden yönetir. Bedeli operatörlerin ve optimizer'ın yazılma süresidir; ayrıntılar Kod mimarisi ve kurallar sekmesinde.

**Yapay zekâ ile yeniden yazımın ekonomisi değişti.** pgrust'ın yazarı Nisan 2026'da başladığını, iki haftada 250.000 satır Rust'a ve Haziran 2026'da Postgres regresyon testlerinin tamamını geçmeye ulaştığını, bunun için yaklaşık 100.000 dolarlık model kullanımı harcadığını yazıyor ([proje günlüğü](https://malisper.me/category/pgrust/)). Kod üretmek artık darboğaz değil; darboğaz doğruluğu kanıtlamak ve üretimde güven kazanmak.

## Önerilen mimari

Öneri: tek süreçte çalışan, sıcak veriyi satır sayfalarında ve soğuk veriyi kolon bloklarında tutan, ikisinin üstünde tek bir MVCC transaction katmanı olan tek düğümlü bir motor.

```mermaid
---
title: Tek süreçte iki depolama biçimi, tek transaction katmanı
---
flowchart TB
    subgraph clients[" "]
        direction LR
        PG["Postgres protokolü"]
        HTTP["HTTP / WebSocket"]
        EMB["Gömülü kütüphane"]
    end
    SQL["<b>SQL katmanı</b><br/>ayrıştırıcı · bağlayıcı · maliyet tabanlı optimizer · plan önbelleği"]
    subgraph exec[" "]
        direction LR
        OLTP["<b>OLTP hızlı yol</b><br/>nokta sorgu, kısa transaction<br/>hazır plan, satır satır yürütme"]
        VEC["<b>Vektörize motor</b><br/>tarama, join, toplama<br/>morsel paralelliği, SIMD"]
    end
    TXN["<b>Transaction yöneticisi</b><br/>MVCC sürüm zincirleri · snapshot isolation · WAL ve grup commit"]
    subgraph storage["Depolama motoru"]
        direction LR
        HOT["<b>Sıcak satır deposu</b><br/>PAX sayfaları, B+ağacı<br/>yeni ve değişen veri"]
        COLD["<b>Soğuk kolon deposu</b><br/>sıkıştırılmış, değişmez<br/>zone map, min/max"]
        IDX["<b>İkincil indeksler</b><br/>B-ağacı, vektör, metin<br/>mantıksal satır kimliği"]
        HOT -- dondurma --> COLD
    end
    BUF["<b>Buffer yöneticisi ve I/O</b><br/>kendi sayfa havuzu · doğrudan I/O (io_uring) · tek bellek bütçesi"]
    GEMS["<b>Gem kancaları</b><br/>tip · fonksiyon · indeks<br/>tablo motoru · arka plan işi · protokol<br/><i>WASM sandbox veya yerel Rust</i>"]
    clients --> SQL --> exec --> TXN --> storage --> BUF
    GEMS -.- SQL
    GEMS -.- exec
    GEMS -.- TXN
    GEMS -.- storage
    GEMS -.- BUF
    style TXN fill:#e3eefb,stroke:#2a74d5
```

Şema yukarıdan aşağı okunur: istemci, SQL, iki yürütme yolu, tek transaction katmanı, depolama. Sıcak depodan soğuk depoya giden ok, bir süre güncellenmeyen blokların arka planda kolon biçimine dondurulmasını gösterir. Gem'ler sağdaki sütundan her katmana bağlanır.

1. **Depolama.** Yeni ve güncellenen satırlar PAX düzenli sıcak sayfalara yazılır. Bir süre dokunulmayan bloklar sıkıştırılmış, değişmez kolon bloklarına dondurulur. Soğuk satırın güncellenmesi, silme işareti ve sıcak depoya yeniden ekleme olur.
2. **Sıkıştırma.** Soğuk bloklarda rastgele erişimi bozmayan hafif kodlamalar (sözlük, frame-of-reference, RLE, bit-packing) varsayılan olur. Böylece nokta sorgu tek satırı, bloğun tamamını açmadan okur. Ağır sıkıştırma (ZSTD) yalnızca arşiv katmanında kullanılır.
3. **Transaction.** Sürümler bellekte delta zinciri olarak tutulur; tabloda yalnızca güncel satır bulunur. Varsayılan izolasyon snapshot isolation, isteğe bağlı serializable. Commit'te WAL fsync edilir; grup commit bu maliyeti eşzamanlı transaction'lara böler.
4. **Yürütme.** Aynı plan iki yoldan çalışır. İndeksle birkaç satıra dokunan sorgular önbelleklenmiş planla satır satır yürür. Tarama ve toplamalar vektörize ve morsel tabanlı paralel çalışır. JIT ilk sürümde yok.
5. **Bellek.** Buffer havuzu, sorgu belleği ve önbellekler tek bir `memory_limit` bütçesini paylaşır. Sınıra yaklaşıldığında en çok bellek kullanan sorgu iptal edilir, sunucu düşmez. Tasarım hedefi (ölçüm değil): boşta 50 MB'ın altı, 256 MB bütçeyle çalışabilme.
6. **I/O.** Kendi buffer yöneticisi ve doğrudan I/O; yalnızca Linux hedeflenir ve io\_uring kullanılır; mmap yok.
7. **Eşzamanlılık.** B-ağaçlarında optimistic lock coupling. Bağlantılar asenkron görevdir; sorgular çekirdek sayısı kadar işçide çalışır.
8. **Arayüz.** Postgres wire protokolü ve Postgres'e yakın SQL lehçesi; aynı motorun gömülü kütüphane modu.
9. **İlk sürümde kapsam dışı.** Dağıtık sharding ve çok yazarlı kümeler. Yüksek erişilebilirlik için WAL akışıyla okuma replikası ikinci aşamada gelir.

## Gem sistemi

Gem'ler üç kademede sunulmalı: derleme zamanı özellikleri, sandbox'lı WASM gem'leri ve imzalı yerel gem'ler. Hibrit depolama motoru gem değil, çekirdektir.

| Kademe | Ne için | Güvenlik | Maliyet |
| --- | --- | --- | --- |
| Cargo feature (derleme zamanı) | Resmî gem'ler; küçük binary isteyen kapatır | Çekirdekle aynı güven düzeyi | Çalışma zamanı maliyeti yok |
| WASM gem (Wasmtime) | Üçüncü taraf fonksiyon, tip, toplama, tablo fonksiyonu, saklı yordam | Sandbox; yalnızca verilen yetkiler | Sınır geçişi maliyeti; Arrow batch arayüzüyle toplu çağrı |
| Yerel gem (C ABI'li dinamik kütüphane) | İndeks türü, tablo motoru gibi performans kritik parçalar | Sandbox yok; imza ve yönetici onayı gerekir | En hızlı; ABI sürümlenmek zorunda |

Rust'ın kararlı bir ABI'si olmadığı için yerel gem arayüzü dar bir C ABI olarak tanımlanmalı. DuckDB aynı yöne gitti: kararlı C API'siyle derlenen tek bir eklenti binary'si 1.4.4'ten 2.0.x'e kadar bütün sürümlere yükleniyor ([quack-rs](https://quack-rs.com/publishing.html)). Postgres'te eklentiler iç yapılara doğrudan bağlandığı için 17.1 gibi küçük bir sürüm ABI'yi kırabildi ([Extensions for Everyone](https://pig.pgsty.com/article/extensions-for-everyone/)).

**Kolon deposunun çekirdekte kalma nedeni.** Kolon deposu eklenti olarak takılırsa transaction, WAL ve optimizer ile ayrı ayrı bütünleştirilmesi gerekir. Sonuç, Postgres analitik eklentilerindeki "içeride iki motor" yapısı olur. Gem'ler çekirdeğin üstüne yetenek ekler, çekirdeğin veri yolunu değiştirmez.

### İlk gem'ler

| Gem | Eklediği | Dayanacağı şey | Karşılaştırılacağı sistem |
| --- | --- | --- | --- |
| `analytics` | Artımlı materialized view, yaklaşık toplamalar (HLL, t-digest), Parquet ve Iceberg içe/dışa aktarım | Çekirdek kolon deposu, Arrow | ClickHouse, DuckDB |
| `vector` | Vektör tipi; bellekte HNSW, diskte DiskANN tarzı graf; RaBitQ kuantizasyonu; filtreyi graf gezinirken uygulayan arama | Çekirdek indeks arayüzü | pgvector + pgvectorscale, Qdrant |
| `search` | BM25 ters indeks, vektörle hibrit sıralama (RRF) | Tantivy | ParadeDB, Elasticsearch |
| `realtime` | Sorgu abonelikleri (değişiklikleri WebSocket ile iter), veritabanı içinde çalışan WASM yordamları, uzamsal indeks, tick zamanlayıcı | WAL değişiklik akışı, WASM kademesi | SpacetimeDB |
| `agent` | Anlık copy-on-write branch, MCP uç noktası, LLM'e uygun şema özeti, satır ve süre bütçeli kuru çalıştırma, zamanda geri alma | Çekirdek MVCC ve sayfa paylaşımı | Neon / Lakebase, Turso |

Geliştirme sırası: analytics (Faz 5), agent ve vector (Faz 6), realtime (Faz 8), search (Faz 9).

**Vektör.** İndeks belleğe sığmadığında disk tabanlı graf belirleyici oluyor: bir pgvectorscale ölçümünde DiskANN, eşit recall'da HNSW'den p95 gecikmede 9 kat hızlı çıktı ([The Build](https://thebuild.com/blog/on-pgvectorscale-and-hybrid-search-without-an-elasticsearch-sidecar/)). Aynı yazı, filtreyi aramadan sonra uygulamanın "10 istedim 3 sonuç geldi" hatasının başlıca nedeni olduğunu not ediyor. RaBitQ, ikili kuantizasyondan yüksek recall ile güçlü sıkıştırma veriyor ([derleme](https://effoma.com/blog/vector-database-performance-benchmark-comparison-2026/)).

**MMORPG (realtime).** Doğrudan rakip SpacetimeDB 2.0. Oyun mantığı veritabanının içinde modül olarak çalışıyor ve değişiklikler abone istemcilere otomatik gidiyor; BitCraft Online'ın bütün sunucu tarafı tek bir veritabanı ([belgeler](https://spacetimedb.com/docs/intro/what-is-spacetimedb/)). Lisansı BSL 1.1, yani açık kaynak tanımına girmiyor ([özet](https://ascii.co.uk/news/article/news-20260302-fb6c0b45/spacetimedb-merges-database-and-application-server-into-sing)). Bu projede fark: oyun durumu, kalıcı ekonomi kayıtları ve oyuncu analitiği aynı veritabanında.

**Agent.** Talep ölçülmüş durumda. Neon, bir branch'in veritabanı boyutundan bağımsız olarak yaklaşık bir saniyede oluştuğunu söylüyor ([Neon Lakebase](https://neon.com/lakebase)). Databricks'in 2026 raporuna göre platformdaki branch'lerin %97'si agent istekleriyle oluşturuluyor ([haber](https://devtoolhub.com/database-provisioning-ai-agents/)). CIDR 2026 makalesi agent sorgularının dört özelliğini sayıyor: ölçek, çeşitlilik, tekrar ve yönlendirilebilirlik. Tekrar özelliği, ortak alt sorguların sonucunu paylaşan bir önbelleği değerli kılar.

## Benchmark stratejisi

Postgres'i geçmek mimarinin beklenen sonucu; ClickHouse'u tek düğümde yakalamak mümkün ama garanti değil. Güvenilirliği rakamın büyüklüğü değil, ölçümün nasıl yapıldığı belirler.

| Benchmark | Ölçtüğü | Rakip | Bugünkü kanıta göre beklenti |
| --- | --- | --- | --- |
| TPC-C (HammerDB TPROC-C) | Yazma ağırlıklı OLTP | PostgreSQL 19 | Geçilebilir. CedarDB 64 istemcide yaklaşık 3 kat bildiriyor; pgrust v0.2 için %30 |
| YCSB, pgbench | Nokta okuma ve yazma | PostgreSQL 19 | Geçilebilir; marj küçük |
| ClickBench (43 sorgu, tek tablo) | Tarama ve toplama | ClickHouse, DuckDB | Başa baş hedeflenmeli. [Tinybird karşılaştırmasına](https://www.tinybird.co/blog/clickhouse-vs-umbra) göre Umbra/CedarDB tek düğümde ClickHouse'tan hızlı; pgrust "en iyi durumda 3 kat" diyor |
| TPC-H | Join ağırlıklı analitik | DuckDB, ClickHouse | Optimizer kalitesine bağlı; en geç olgunlaşan kısım |
| CH-benCHmark | Aynı anda TPC-C ve analitik | Postgres + ClickHouse ikilisi | Asıl vitrin: ikilinin toplam belleği ve veri gecikmesiyle karşılaştır |
| Küçük makine karma yükü (2 vCPU, 1 GB) | Bellek kısıtında davranış | Aynı makinede Postgres + ClickHouse | Projeye özgü kategori |

ClickHouse'un geride bırakılması beklenmeyen alanları: çok düğümlü ölçek, çok büyük veri hacmi ve geniş entegrasyon yelpazesi (90'dan fazla dosya biçimi, 50'den fazla dış sistem).

**Raporlama kuralları.** [rupg-bench](https://github.com/tamnd/rupg-bench) projesinin kuralları iyi bir şablon. Her iddia tek bir makine, tek bir metrik ve ölçülmüş bir taban değer içerir. İki taraf da proje tarafından ölçülür; yayımlanmış rakamlar yalnızca referanstır. Dayanıklılık ayarı iki tarafta aynıdır ve varsayılan yapılandırma kullanılır. Her sistemin belleği ve CPU'su kendi cgroup'unda ölçülür. Kaçırılan hedefler de aynı ayrıntıyla yayımlanır.

"En iyi durumda N kat" biçimindeki rakamlar veritabanı topluluğunda güven kaybettirir. Tek ve tekrar üretilebilir bir başlık rakamı, onlarca seçilmiş sorgu sonucundan daha etkilidir.

## Güvenlik ve doğruluk

Yeni bir veritabanına güveni hız değil, kanıtlanabilir doğruluk kazandırır. Test altyapısı motorun ilk satırlarıyla birlikte yazılmalı.

- **Deterministik simülasyon testi (DST).** Saat, ağ, disk ve rastgelelik arayüzlerin arkasına alınır. Testte tek iş parçacıklı, tohumlanabilir bir zamanlayıcı hepsini yönetir ve yarım yazma, fsync hatası, çökme gibi arızaları enjekte eder. FoundationDB ve TigerBeetle'ın yöntemi budur. AWS, Aurora DSQL için Rust'ta turmoil çatısını geliştirdi ([makale](https://arxiv.org/pdf/2607.13276)); S2 aynı yaklaşımı Tokio üzerinde uyguladı ([yazı](https://s2.dev/blog/dst)). DST sonradan eklenemez; mimari karardır.
- **SQL doğruluğu.** sqllogictest külliyatı, SQLancer ile mantık hatası avı ve Postgres'e karşı diferansiyel test. pgrust, Postgres'in 46.066 regresyon testini ölçüt aldı.
- **Biçimsel doğrulama.** Saf fonksiyonlar için Kani. pgrust 1.397 fonksiyonu bu yolla doğruladığını bildiriyor.
- **Bellek güvenliği.** `unsafe` yalnızca buffer yöneticisi, SIMD çekirdekleri ve FFI sınırında kullanılır; bu modüller Miri ve fuzzing altında çalıştırılır.
- **Dayanıklılık varsayılanı.** Commit, WAL fsync edilmeden onaylanmaz. ClickHouse'un varsayılanı bunun tersidir.
- **Erişim güvenliği.** TLS, SCRAM kimlik doğrulama, rol tabanlı yetki, satır düzeyi güvenlik ve denetim günlüğü çekirdekte yer alır.
- **Gem güvenliği.** WASM gem'leri yalnızca açıkça verilen yetkilerle çalışır; dosya ve ağ erişimi varsayılan olarak kapalıdır, bellek ve süre kotası uygulanır. Yerel gem'ler imzasız yüklenmez.

## Rakipler, konumlandırma ve lisans

2027'ye girerken "Rust ile yazılmış, Postgres konuşan, analitikte hızlı" veritabanı fikrinin en az üç uygulaması var. Proje bunlarla aynı cümleyle tanıtılırsa ayırt edilemez.

| Sistem | Dil ve lisans | Durum (Aralık 2026) | Bu projeye göre farkı |
| --- | --- | --- | --- |
| [CedarDB](https://cedardb.com/docs/licensing/) | C++, kapalı kaynak | Ücretsiz Community Edition 64 GiB veri sınırlı | En güçlü HTAP teknolojisi; açık değil |
| [pgrust](https://github.com/malisper/pgrust) | Rust, AGPL-3.0 | v0.4-beta; üretim hedefi 2027 Ç1; dışarıdan PR kabul etmiyor | Postgres ile birebir uyumu hedefliyor; C eklentilerini yükleyemiyor |
| [Turso](https://www.theregister.com/databases/2026/07/29/after-rewriting-sqlite-in-rust-turso-turns-its-sights-on-postgres/5279835) | Rust | SQLite uyumlu motor; Temmuz 2026'da aynı çekirdek üstünde deneysel Postgres ön yüzü duyuruldu | Gömülü ve agent başına veritabanı; analitik odağı yok |
| [rupg](https://github.com/tamnd/rupg-bench) | Rust | Erken aşama; hedefleri PostgreSQL 19, ClickHouse ve DuckDB'ye karşı tanımlı; yayımlanmış sonuç yok | Aynı iddia |
| [ClickHouse Managed Postgres](https://clickhouse.com/blog/postgres-managed-by-clickhouse) + ClickHouse | C ve C++ | 2026'da açık beta | İki motor, CDC ile bağlı |
| [Databricks Lakebase (Neon)](https://neon.com/lakebase) | Postgres tabanlı | Şubat 2026'dan beri genel kullanımda | Branch ve sıfıra ölçekleme; bulut hizmeti |
| [SpacetimeDB 2.0](https://spacetimedb.com/docs/intro/faq/) | Rust, BSL 1.1 | Bir MMORPG'yi üretimde çalıştırıyor | Gerçek zamanlı oyun odağı; analitik yok |

**Konumlandırma önerisi.** "Tek binary, tek bellek bütçesi: 256 MB'ta açılır, Postgres gibi konuşur, kolon motoru gibi tarar, gem'lerle büyür." Rakiplerin hiçbiri şu dördünü açık kaynak tek pakette sunmuyor: küçük makinede karma yük, sandbox'lı gem sistemi, gerçek zamanlı abonelik ve agent branch'i.

**2027'de ilgi çekmenin koşulları.** Tekrar üretilebilir tek bir başlık ölçümü (örneğin "1 GB RAM'de Postgres + ClickHouse ikilisinin işini yapar"), tek komutla kurulum, mevcut Postgres sürücüleriyle çalışma ve doğruluk kanıtının açıkça yayımlanması. AI ile yazılmış veritabanlarının çoğaldığı bir yılda topluluk en çok sonuncusuna bakacak.

**Lisans.** Karar: sunucu çekirdeği ve resmî gem'ler AGPL-3.0; sürücüler, istemci SDK'ları ve gem arayüzü Apache-2.0; kontrol düzlemi kapalı kaynak. Kendi sunucusuna kuran kullanıcıya ek yükümlülük doğmaz; Columnite'ı değiştirip servis olarak sunan, değişikliklerini yayımlamak zorundadır. AGPL barındırmayı yasaklamaz; asıl ayrışma kontrol düzlemi, marka ve uzmanlıktan gelir. BSL ve SSPL gibi lisanslar açık kaynak sayılmadığı için hedefle çelişir. Bileşen bazında ayrıntı Kod mimarisi ve kurallar sekmesinde.

## Yol haritası

Önerilen plan dört çeyrekte açık betaya ulaşır; her aşama, bir sonrakine geçmeden önce sağlanması gereken ölçülebilir bir kapıyla biter. Takvim bir öneridir ve ekip büyüklüğüne bağlıdır.

```mermaid
---
title: Dört aşamada açık betaya, her aşamanın bir çıkış kapısı var (varsayım 2–3 tam zamanlı mühendis ve AI agent desteği)
---
flowchart LR
    S1["<b>1. Depolama</b><br/>2027 Ç1 · Faz 0–1<br/>WAL, buffer yöneticisi,<br/>B+ağacı, satır deposu"]
    S2["<b>2. Transaction, SQL</b><br/>2027 Ç2 · Faz 2<br/>MVCC, SQL çekirdeği,<br/>Postgres protokolü"]
    S3["<b>3. Analitik motor</b><br/>2027 Ç3 · Faz 3<br/>soğuk kolon deposu,<br/>vektörize motor"]
    S4["<b>4. Açık beta</b><br/>2027 Ç4 · Faz 4–5<br/>optimizer, gem arayüzü,<br/>analytics gem"]
    G1{{"Dayanıklılık kapısı<br/>simülasyonda veri kaybı yok"}}
    G2{{"Doğruluk kapısı<br/>TPC-C tutarlı, anomali yok"}}
    G3{{"Hız kapısı<br/>ClickBench ve CH-benCH"}}
    G4{{"Güven kapısı<br/>TPC-H doğru, 3 pilot"}}
    S1 --> G1 --> S2 --> G2 --> S3 --> G3 --> S4 --> G4
    style S4 fill:#e3eefb,stroke:#2a74d5
```

Bir aşamanın kapısı geçilmeden sonrakine başlanmaz; takvim kayarsa kapsam değil tarih değişir.

1. **Depolama (Faz 0–1).** Simülasyon altyapısı, buffer yöneticisi, WAL ve kurtarma, B+ağacı, sıcak satır deposu. Kapı: rastgele çökme ve disk hatası enjekte edilen simülasyonda veri kaybı yok.
2. **Transaction ve SQL (Faz 2).** MVCC, SQL çekirdeği, OLTP yürütücü, Postgres wire protokolü. Kapı: TPC-C tutarlılık koşulları sağlanıyor ve izolasyon anomalisi yok.
3. **Analitik motor (Faz 3).** Soğuk kolon deposu, dondurucu, vektörize operatörler, morsel zamanlayıcı. Kapı: ClickBench'in 43 sorgusu doğru sonuç veriyor, CH-benCHmark koşuyor. Teknik önizleme 30 Eylül 2027'de yayımlanır.
4. **Açık beta (Faz 4–5).** Maliyet tabanlı optimizer, geniş SQL, gem arayüzü ve analytics gem'i. Kapı: TPC-H doğru, üç pilot kullanıcı 30 gün veri kaybı olmadan çalıştı. Açık beta 17 Aralık 2027'de yayımlanır.

2028 takvimi: agent ve vector gem'leri, replikasyon ve operasyon, realtime gem'i, ardından search gem'i ve Aralık 2028'de 1.0. On fazın iş listeleri ve çıkış kapıları Faz planı sekmesinde.

Takvimin dayanağı ve sınırı: pgrust iki kişi ve AI agent'lerle yaklaşık altı ayda sıfırdan betaya geldi. Ancak o proje var olan bir tasarımı, 46.066 testlik hazır bir doğruluk ölçütüne karşı yeniden yazdı. Yeni bir tasarımda böyle bir ölçüt yok; doğruluk altyapısını kurmak takvimin en belirsiz kalemi.

## Riskler ve açık kararlar

En büyük risk teknik değil: aynı fikri uygulayan projelerin arasında ayırt edilememek ve doğruluğa güven kazanamamak.

| Risk | Etki | Azaltma |
| --- | --- | --- |
| pgrust veya Turso'nun aynı alanı 2027 başında doldurması | Yüksek | Hızda değil; küçük ayak izi, gem sistemi, realtime ve agent özelliklerinde farklılaş |
| Veri kaybına yol açan hata | Çok yüksek | Deterministik simülasyon ilk günden; beta boyunca açık "üretimde kullanmayın" uyarısı |
| Optimizer kalitesi (join sırası, kardinalite tahmini) | Yüksek | Kanıtlanmış algoritmalarla başla; DuckDB'yi karşılaştırma ölçütü yap; TPC-H'yi erken ölç |
| Kapsam kayması (çekirdek ve beş gem aynı anda) | Yüksek | Çekirdek ve tek vitrin gem; diğerleri üçüncü aşamadan sonra |
| Dondurma işleminin nokta sorgu ve güncellemeyle etkileşimi | Orta | Colibri tasarımını izle; CH-benCHmark sürekli entegrasyonda koşsun |
| Postgres uyum beklentisi | Orta | Uyum seviyesini açıkça ilan et; uyumsuzlukları belgeleyerek yayımla |

**Verilen kararlar (7 Aralık 2026)**

| Konu | Karar |
| --- | --- |
| Proje adı | Columnite; uygunluğu proje sahibi tarafından doğrulandı |
| Lisans | Sunucu çekirdeği ve resmî gem'ler AGPL-3.0; sürücüler, SDK'lar ve gem arayüzü Apache-2.0; kontrol düzlemi kapalı kaynak |
| Postgres uyum seviyesi | Yalnızca wire protokolü ve Postgres'e yakın SQL lehçesi; birebir uyum hedef değil |
| Gem sırası | analytics, agent (vector ile birlikte), realtime, search |
| Hedef platform | Yalnızca Linux |
| Yürütme motoru | Kendi vektörize motor; DataFusion kullanılmayacak |
| GUI ve yönetilen servis | 1.0 sonrasında; kullandıkça öde modeli; sırasıyla Google Cloud, AWS, Azure |
| Ekip ve bütçe | Ekip kısıt değil. Nakit bütçe kısıtlı; AI agent kullanımı Claude Max planıyla karşılanır |
| Nesne depolama | AWS S3, Cloudflare R2 ve Google Cloud Storage desteği: dış dosyalar Faz 5'te, yedek ve soğuk katman Faz 7'de; Azure Blob Storage 1.0 sonrasında |

**Kararlardan doğan Faz 0 işleri**

- [ ] Lisans dosyalarının (değiştirilmemiş AGPL-3.0 ve Apache-2.0 metinleri), gem istisnası notunun ve hazır şablondan alınan katkı sözleşmesinin (CLA) depoya eklenmesi.
- [ ] crates.io adının, GitHub organizasyonunun ve alan adının ayrılması.

Bilinçli olarak yapılmayanlar: hukukçu incelemesi, marka tescili, ücretli güvenlik incelemesi ve ücretli tutarlılık denetimi. Yerlerine standart lisans metinleri, sürekli bulanık test ve depoda yayımlanan, herkesin yeniden koşabileceği tutarlılık testleri kullanılır. Yönetilen servis ve bulut altyapısı 1.0 sonrasının işidir.

## Kaynaklar

İnceleme, sistemlerin mimari makaleleri ve resmî belgeleri üzerinden yapıldı; kaynak kod depoları satır satır okunmadı. Performans rakamlarının tamamı ilgili projelerin kendi yayımladığı ölçümlerdir, bağımsız olarak tekrarlanmadı.

**Tam metni okunan sayfalar**

- [HTAP is Dead](https://neon.com/blog/htap-is-dead), Zhou Sun, Mayıs 2025
- [Colibri: hibrit depolama motoru](https://cedardb.com/blog/colibri/), CedarDB, Ağustos 2024
- [The Part of PostgreSQL We Hate the Most](https://www.cs.cmu.edu/~pavlo/blog/2023/04/the-part-of-postgresql-we-hate-the-most.html), Pavlo ve Zhang, 2023
- [ClickHouse: Lightning Fast Analytics for Everyone](https://clickhouse.com/docs/academic_overview), VLDB 2024 makalesinin belge sürümü
- [pgrust deposu](https://github.com/malisper/pgrust) ve [proje günlüğü](https://malisper.me/)
- [rupg-bench deposu](https://github.com/tamnd/rupg-bench)

**Arama sonuçlarındaki özetlerinden yararlanılan sayfalar**

- Postgres: [PostgreSQL 19 duyurusu](https://www.postgresql.org/about/news/postgresql-19-released-3449/), [PostgreSQL 19 özeti](https://getvoroa.com/blog/postgresql-19-whats-new/)
- ClickHouse: [düşük bellek ayarları (Altinity)](https://kb.altinity.com/altinity-kb-setup-and-maintenance/configure_clickhouse_for_low_mem_envs/), [kullanım önerileri](https://clickhouse.com/docs/guides/oss/best-practices/tips), [güncellemeler](https://clickhouse.com/docs/concepts/features/operations/update/overview), [Managed Postgres duyurusu](https://clickhouse.com/blog/postgres-managed-by-clickhouse)
- Araştırma: [Umbra](https://vldb.org/cidrdb/2020/umbra-a-disk-based-system-with-in-memory-performance.html), [mmap](https://db.cs.cmu.edu/mmap-cidr2022/), [morsel paralelliği](https://db.in.tum.de/~leis/papers/morsels.pdf), [derleme ve vektörizasyon](https://ir.cwi.nl/pub/28470/28470.pdf), [io\_uring](https://arxiv.org/abs/2512.04859), [agent-first veri sistemleri](https://vldb.org/cidrdb/2026/supporting-our-ai-overlords-redesigning-data-systems-to-be-agent-first.html), [eklenti sistemleri incelemesi](https://www.vldb.org/pvldb/vol18/p1962-kim.pdf), [HTAP taraması](https://arxiv.org/html/2404.15670v1)
- Rakipler: [CedarDB lisansı](https://cedardb.com/docs/licensing/), [Turso'nun Postgres duyurusu](https://www.theregister.com/databases/2026/07/29/after-rewriting-sqlite-in-rust-turso-turns-its-sights-on-postgres/5279835), [SpacetimeDB](https://spacetimedb.com/docs/intro/what-is-spacetimedb/), [Neon Lakebase](https://neon.com/lakebase)
- Test: [Aurora DSQL makalesi](https://arxiv.org/pdf/2607.13276), [S2: async Rust için DST](https://s2.dev/blog/dst), [TigerBeetle: protokol farkındalıklı DST](https://tigerbeetle.com/blog/2026-08-20-protocol-aware-dst)
- Vektör arama: [pgvectorscale ve hibrit arama](https://thebuild.com/blog/on-pgvectorscale-and-hybrid-search-without-an-elasticsearch-sidecar/), [2026 vektör veritabanı derlemesi](https://effoma.com/blog/vector-database-performance-benchmark-comparison-2026/)
