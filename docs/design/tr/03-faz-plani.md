# Faz planı

Plan on fazdan oluşur: 2027'de çekirdek, analitik motor ve analytics gem'i; 2028'de agent, operasyon, realtime ve 1.0. Süreler 2–3 tam zamanlı mühendis ve Claude Max planı üzerinden AI agent desteği varsayımıyla verilmiş tahminlerdir.

## Genel bakış

Açık beta Aralık 2027'de, 1.0 sürümü Aralık 2028'de hedeflenir. 2027 çekirdeğe ve analitiğe; 2028 agent, operasyon ve realtime'a ayrılmıştır.

```mermaid
gantt
    title Açık beta Aralık 2027, 1.0 Aralık 2028 (on faz ve üç yayın; süreler tahmindir)
    dateFormat YYYY-MM-DD
    axisFormat %Y-%m
    section 2027
    Faz 0 · Temel :p0, 2027-01-04, 2027-01-29
    Faz 1 · Depolama :p1, 2027-02-01, 2027-03-31
    Faz 2 · Transaction, SQL :p2, 2027-04-01, 2027-06-30
    Faz 3 · Analitik motor :p3, 2027-07-01, 2027-09-30
    Teknik önizleme :milestone, m1, 2027-09-30, 0d
    Faz 4 · Optimizer :p4, 2027-10-01, 2027-11-19
    Faz 5 · analytics gem :p5, 2027-10-18, 2027-12-17
    Açık beta :crit, milestone, m2, 2027-12-17, 0d
    section 2028
    Faz 6 · agent, vector :p6, 2028-01-03, 2028-03-31
    Faz 7 · Operasyon :p7, 2028-02-01, 2028-05-31
    Faz 8 · realtime gem :p8, 2028-04-03, 2028-08-31
    Faz 9 · 1.0 ve search :p9, 2028-07-03, 2028-12-15
    1.0 sürümü :milestone, m3, 2028-12-15, 0d
```

Çubuklar fazları, baklavalar yayınları gösterir; kesikli çizgi açık beta tarihidir. Faz 4 ile 5 ve 2028'deki fazlar kısmen paralel yürür, çünkü farklı kişilerin işidir.

| Yayın | Tarih | İçerik | Verilen söz |
| --- | --- | --- | --- |
| Teknik önizleme | 30 Eylül 2027 | Tek düğüm; OLTP ve analitik aynı motorda; Postgres sürücüleriyle bağlantı; ilk karşılaştırmalı ölçümler | Denemek içindir; disk biçimi değişebilir; üretimde kullanılmaz |
| Açık beta | 17 Aralık 2027 | Maliyet tabanlı optimizer, geniş SQL, gem arayüzü, analytics gem'i, yerel yedekleme | Veri kaybı hatası en yüksek öncelikle düzeltilir; sürümler arası dışa aktar ve geri yükle yolu vardır |
| 1.0 | 15 Aralık 2028 | agent, vector, realtime ve search gem'leri; replikasyon; belirli ana geri dönüş; dondurulmuş biçimler | Yerinde yükseltme; biçim ve gem arayüzü uyumluluğu |

## Faz disiplini ve iş bölümü

Her faz dört parçayla tanımlanır: amaç, numaralı işler, ölçülebilir çıkış kapısı ve bilinçli olarak yapılmayanlar. Bir faz, kapısındaki bütün maddeler sağlanmadan kapanmaz.

**Kapı kuralları**

1. Kapı maddesi ölçülebilir olmalıdır: bir test geçer, bir sayı ölçülür, bir rapor yayımlanır.
2. Takvim kayarsa tarih değişir; kapı gevşetilmez ve kapsam sessizce daraltılmaz.
3. Kapı sonuçları depoda `docs/gates/faz-N.md` olarak yayımlanır: her madde, kanıtı ve ölçüm komutu.
4. Kapıdaki performans hedefleri tutmazsa faz yine kapanabilir; koşul, farkın ölçülüp yayımlanması ve nedeninin bir sonraki fazın iş listesine girmesidir. Doğruluk maddelerinde bu esneklik yoktur.
5. Her faz sonunda bir demo, bir karşılaştırmalı ölçüm raporu ve bir geriye bakış yapılır; sonraki fazın iş listesi buna göre güncellenir.

**Üç iş hattı**

| Hat | Sahip olduğu crate'ler | 2027'deki ağırlık merkezi |
| --- | --- | --- |
| A · Depolama ve transaction | buffer, wal, btree, hot, cold, encoding, txn, storage, catalog | Faz 1–2: çekirdek; Faz 3: kolon deposu ve dondurucu |
| B · Sorgu ve yürütme | types, parser, plan, binder, optimizer, functions, exec | Faz 2: OLTP yolu; Faz 3: vektörize motor; Faz 4: optimizer |
| C · Altyapı ve uçlar | sys, sim, sqltest, bench, session, pgwire, http, gem-api, gem-host, sürüm ve belgeler | Faz 0: simülasyon ve ölçüm; Faz 2: protokol; Faz 5: gem arayüzü |

İki kişilik ekipte A ve C hatları Faz 0–1'de birlikte yürür, B hattı Faz 1'in ikinci yarısında başlar. Üçüncü kişi geldiğinde C hattını devralır.

**AI agent'lerin kullanılacağı yerler**

| İş türü | Agent kullanımı | Neden |
| --- | --- | --- |
| SQL fonksiyonları, operatörler, lehçe ayrıntıları | Yoğun | PostgreSQL ve DuckDB hazır karşılaştırma ölçütüdür; hata hemen görünür |
| Protokol ve sürücü uyumu | Yoğun | Sürücü test paketleri ölçüttür |
| Kodlamalar ve SIMD çekirdekleri | Yoğun | Gidiş-dönüş ve skaler karşılaştırma testleri ölçüttür |
| Test üretimi, simülasyon iş yükleri, bulanık test hedefleri | Yoğun | Daha çok test her zaman kazançtır |
| Buffer yöneticisi, WAL, kurtarma, MVCC, latch'ler | İnsan yazar; agent inceleme ve test yazımında yardımcıdır | İnce değişmezler; hatanın bedeli veri kaybıdır |
| Kalıcı biçim tasarımı, gem ABI tasarımı | İnsan | Geri alınması en pahalı kararlar |

Agent kullanımı Claude Max planı üzerinden yürür. Planın kullanım sınırları agent iş hacmini belirlediği için öncelik, tabloda "yoğun" işaretli ve hazır karşılaştırma ölçütü olan işlere verilir. Planda nakit gerektiren tek kalem ölçüm makineleridir; hukukçu, marka tescili ve ücretli denetim yoktur.

## Faz 0 · Temel (4–29 Ocak 2027)

Amaç: motorun ilk satırı yazılmadan önce kuralları, simülasyon altyapısını ve karşılaştırma tabanını kurmak.

**İşler**

1. **Depo iskeleti.** 25 boş crate'li workspace, sabitlenmiş derleyici, `rustfmt` ve `clippy` ayarları, `cargo-deny`, `xtask check-layers`, lisans dosyası, katkı rehberi, ADR şablonu.
2. **İlk ADR'ler.** K1–K9 kararlarının her biri için bir kayıt; lisans dosyaları, gem istisnası metni ve katkı sözleşmesi (CLA) bu fazda depoya eklenir.
3. **CI.** PR hattı (derleme, lint, birim test, katman denetimi) ve gece hattı (uzun simülasyon, Miri, bulanık test, benchmark). x86-64 ve aarch64 koşucuları.
4. **`columnite-base`.** Kimlik türleri, hata iskeleti ve SQLSTATE tablosu, yapılandırma yükleyici, `MemoryBudget` ve `MemoryReservation`, CRC32C, metrik sayaçları.
5. **`columnite-sys` arayüzleri.** `Disk`, `Net`, `Clock`, `Rng`, `Executor`; hizalı tampon türü; nesne depolama arayüzü ve bellek-içi sim uygulaması.
6. **`sim` arka ucu.** Tek iş parçacıklı deterministik yürütücü, sanal saat, bellek-içi disk (fsync edilmemiş verinin kaybolabildiği yazma önbelleğiyle), arıza enjeksiyon kancaları, tohumdan yeniden üretim.
7. **`uring` arka ucu.** İşçi başına halka, çekirdeğe sabitleme, O\_DIRECT dosya işlemleri, kayıtlı tampon havuzu, TCP kabul ve okuma/yazma, zamanlayıcılar, iş çalan morsel kuyruğu.
8. **Simülasyon koşucusu iskeleti.** Tohum döngüsü, iş yükü ve denetleyici arayüzleri, başarısız tohumun küçültülmesi ve kaydı.
9. **Ölçüm düzeneği ve tabanlar.** TPC-C, ClickBench ve YCSB sürücüleri; her sistemin belleğini ve işlemcisini kendi cgroup'unda ölçme. Aynı makinelerde PostgreSQL 19 ve ClickHouse taban ölçümleri. İki sabit makine: ClickBench'in standart örnek türü ve 2 vCPU / 2 GB'lık küçük makine.
10. **Ad ve kimlik.** Ad Columnite olarak belirlendi. Uygunluğu doğrulandı. Kalan iş: crates.io adını, GitHub organizasyonunu ve alan adını ayırmak.

**Çıkış kapısı**

- [ ] Aynı tohum iki ayrı çalıştırmada bayt bayt aynı olay izini üretiyor; bu denetim CI'da.
- [ ] Sim disk üzerinde "yaz, fsync, çök, oku" senaryosu bir milyon tohumda beklenen semantiği veriyor.
- [ ] `uring` arka ucu dosya gidiş-dönüş ve TCP yankı testlerini iki mimaride geçiyor.
- [ ] PostgreSQL 19 ve ClickHouse taban ölçümleri iki makinede yapıldı ve depoda yayımlandı.
- [ ] Katman denetimi ve yasak API lint'leri CI'da zorunlu.
- [ ] Lisans dosyaları, gem istisnası notu ve CLA depoda; SPDX ve CLA denetimleri CI'da.

**Kapsam dışı.** Depolama, SQL ve protokolle ilgili hiçbir kod.

## Faz 1 · Depolama çekirdeği (1 Şubat – 31 Mart 2027)

Amaç: transaction'ı henüz olmayan ama çökmeye dayanıklı bir sayfa deposu, B+ağacı ve sıcak satır deposu.

**İşler**

1. **Buffer yöneticisi.** 16 KiB çerçeveler, sayfa tablosu, optimistic latch (sürüm sayacı ve özel bit), saat algoritmasıyla tahliye, kirli sayfa yazıcı, okuma-önü, `memory_limit`'e bağlı esnek boyut.
2. **Sayfa eşleme katmanı.** Mantıksal sayfa kimliğini dosya konumuna çeviren ağaç, boş alan yönetimi, dosya büyütme. Branch için gereken dolaylama burada kurulur.
3. **WAL.** Kayıt biçimi, 64 MiB segmentler, LSN tahsisi, grup commit görevi, tam sayfa görüntüsü, segment geri dönüşümü.
4. **Kurtarma v1.** Analiz ve yeniden yapma geçişleri, bulanık checkpoint, çift kopyalı manifest.
5. **B+ağacı.** Değişken uzunluklu anahtar, önek kırpma, optimistic lock coupling ile arama, ekleme ve silme, WAL'lı bölünme ve birleşme, aralık tarayıcı, toplu yükleme.
6. **`columnite-types` v1.** Temel tipler, `Datum`, karşılaştırma ve bayt düzeyinde sıralanabilir anahtar kodlaması.
7. **Sıcak satır sayfası.** PAX düzeni, null bitmap'i, değişken uzunluk alanı, taşma sayfaları.
8. **Satır kimliği ağacı ve tablo iskeleti.** RowId tahsisi; transaction'sız `insert`, `get`, `update`, `delete`, `scan`; ikincil indeks bakımı.
9. **Araçlar.** `columnitectl check` (sağlamalar ve ağaç değişmezleri), `columnitectl dump-wal`, `columnitectl dump-page`.
10. **Simülasyon senaryoları.** Rastgele işlem dizileri, her G/Ç noktasında çökme, başvuru modeli olarak bellek-içi sıralı harita. Arızalar: yarım yazma, kayıp yazma, bit bozulması, disk dolması, yavaş disk.
11. **Eşzamanlılık testleri.** Latch ve B+ağacı için shuttle senaryoları; `unsafe` modüller için Miri.
12. **Mikro ölçümler.** B+ağacı arama ve ekleme hızı, commit gecikmesi, sayfa ıskası maliyeti; io\_uring seçenekleri (kayıtlı tamponlar, toplu gönderim) ölçülerek seçilir.
13. **Hat B'nin erken başlangıcı.** Ayrıştırıcı sarmalayıcısı, lehçe süzgeci ve plan gösterimi taslağı; depolamaya bağımlı olmadığı için paralel yürür.

**Çıkış kapısı**

- [ ] Simülasyon: on milyon tohumda onaylanmış hiçbir yazma kaybolmuyor, onaylanmamış hiçbir yazma yarım görünmüyor.
- [ ] Enjekte edilen her bit bozulması sağlamayla yakalanıyor; sessiz bozulma yok.
- [ ] Tam sayfa görüntüsü, yarım yazılmış her sayfayı kurtarmada onarıyor.
- [ ] B+ağacı bir milyar anahtarla yüklenip doğrulandı; shuttle altında eşzamanlı arama ve ekleme temiz.
- [ ] `unsafe` içeren modüller Miri altında temiz.
- [ ] Boş motorun bellek kullanımı ölçüldü ve 50 MB hedefiyle karşılaştırıldı.
- [ ] Dört kalıcı biçimin belgesi `docs/format/` altında.

**Kapsam dışı.** MVCC, SQL, protokol, kolon deposu.

## Faz 2 · Transaction, SQL çekirdeği, protokol (1 Nisan – 30 Haziran 2027)

Amaç: bir Postgres sürücüsüyle bağlanılan, ACID garantili, TPC-C koşturabilen bir satır veritabanı.

**İşler: transaction (hat A)**

1. **Transaction yöneticisi.** Zaman damgası üreteci, etkin transaction tablosu, delta sürüm zinciri, görünürlük kuralları.
2. **İzolasyon.** READ COMMITTED (ifade başına anlık görüntü, çakışmada bekle ve yeniden değerlendir) ve REPEATABLE READ (snapshot isolation, çakışmada 40001).
3. **Yazma çakışması.** Zincir başı kilidi, bekleme kuyruğu, bekleme grafiğiyle kilitlenme tespiti, `lock_timeout`.
4. **Commit hattı.** Commit kaydı, erken kilit bırakma, grup commit, onaydan önce fsync; ROLLBACK ve SAVEPOINT.
5. **Kurtarma v2.** WAL'da geri alma verisi, üç geçişli kurtarma, telafi kayıtları.
6. **Çöp toplama.** En eski anlık görüntü ufku, sürüm belleği bütçesi, "anlık görüntü çok eski" politikası.
7. **İndeksler ve MVCC.** Benzersizlik denetimi, eski indeks girdilerinin temizliği.
8. **Katalog.** Sistem tablolarının önyüklemesi, transaction'lı DDL, şema sürümü.

**İşler: sorgu (hat B)**

9. **Bağlayıcı.** Ad çözümleme, tip denetimi, örtük dönüşüm kuralları.
10. **Basit optimizer.** Yüklem itme, kural tabanlı indeks seçimi, join sırası yazıldığı gibi.
11. **OLTP yürütücü.** Satır programı yorumlayıcısı: indeks araması, kısa aralık taraması, indeks join, iç içe döngü join, küçük sıralama, limit, temel toplamalar; INSERT, UPDATE, DELETE.
12. **Fonksiyon çekirdeği.** `scalar_fn!` makrosu; aritmetik, karşılaştırma, mantık, temel metin ve tarih fonksiyonları.
13. **Plan önbelleği ve hazır ifadeler.**

**İşler: uçlar ve test (hat C)**

14. **Oturum katmanı.** Transaction durumu, ayarlar, roller, tablo düzeyi yetki.
15. **Protokol.** Başlangıç, TLS, SCRAM, basit ve genişletilmiş sorgu, metin ve ikili biçimler, iptal, COPY (metin ve CSV).
16. **Sürücü matrisi.** Sekiz sürücü için bağlanma, sorgu, hazır ifade, transaction ve COPY testleri.
17. **Gömülü yüz v0.** Aynı oturum arayüzü, süreç içinde.
18. **Simülasyon.** Banka transferi ve TPC-C benzeri iş yükleri; izolasyon anomalisi denetleyicisi; uzun transaction ve çöp toplama senaryoları.
19. **SQL testleri.** sqllogictest koşucusu, PostgreSQL diferansiyel koşucusu, izinli farklar listesi.
20. **TPC-C.** Sürücü, tutarlılık denetimleri, PostgreSQL 19 ile ilk karşılaştırmalı ölçüm.

**Çıkış kapısı**

- [ ] TPC-C tutarlılık koşulları her koşudan sonra sağlanıyor.
- [ ] Simülasyonda on milyon tohum: seçilen izolasyon düzeyinin izin verdikleri dışında anomali yok.
- [ ] Rastgele `kill -9` döngüsü 24 saat sürdü; onaylanmış veri kaybı yok.
- [ ] Sekiz sürücünün test paketleri geçiyor.
- [ ] TPC-C ölçümü PostgreSQL 19 ile aynı makinede yapıldı ve yayımlandı. Hedef: çekirdek başına en az eşit işlem hızı ve küçük makinede daha düşük bellek.
- [ ] Lehçe farkları belgesinin ilk sürümü yayımda.

**Kapsam dışı.** Analitik sorgular, paralel yürütme, kolon deposu, yabancı anahtar, görünümler.

## Faz 3 · Kolon deposu ve vektörize motor (1 Temmuz – 30 Eylül 2027)

Amaç: aynı tablolarda analitik sorguları kolon motoru hızında çalıştırmak ve teknik önizlemeyi yayımlamak.

**İşler: depolama (hat A)**

1. **Kodlamalar.** Sözlük, frame-of-reference ve bit paketleme, delta, RLE, sabit değer; metin için FSST; kayan nokta için ALP. Blok başına örneklemeyle kodlama seçici.
2. **Soğuk blok biçimi.** Yazıcı ve okuyucu, mini vektörler, zone map, blok dizini, sağlama.
3. **Dondurucu.** Aday seçimi, blok yazımı, tek kayıtla atomik geçiş, sıcak sayfaların serbest bırakılması, yazma yüküne göre geri basınç.
4. **Soğuk veride değişiklik.** Zaman damgalı silme bitmap'i, güncellemenin silme ve ekleme olarak işlenmesi, çok silinmiş blokların yeniden yazımı.
5. **Soğuk nokta erişimi.** RowId'den blok ve konuma, tek mini vektör çözme, blok dizini önbelleği.
6. **Toplu yükleme.** Paralel COPY ve doğrudan soğuk blok üreten yükleme yolu.
7. **İstatistik v1.** Blok başına min, max, null sayısı ve HyperLogLog; tablo satır sayısı.

**İşler: yürütme (hat B)**

8. **Vektör türleri.** Düz, sabit, sözlük ve dizi görünümü vektörleri; seçim vektörü; geçerlilik bitmap'i.
9. **SIMD çekirdekler.** Karşılaştırma, aritmetik, hash, bit paketleme çözme; AVX2, AVX-512 ve NEON için çalışma anında seçim; her çekirdeğin skaler eşdeğeriyle karşılaştırma testi.
10. **Tarama.** Filtre itme, zone map budama, kodlanmış veri üstünde filtre, geç materyalizasyon; sıcak sayfalar ve soğuk bloklar için tek kaynak arayüzü.
11. **Operatörler.** Filtre, projeksiyon, hash toplama, hash join (bloom filtresiyle), sıralama, Top-N, limit, birleşim.
12. **Pipeline kurucu ve morsel zamanlayıcı.** OLTP önceliği, sorgu iptali, uzun sorgunun önceliğinin düşmesi.
13. **Yol seçimi.** Maliyet eşiği, hızlı yoldan vektörize yola geri düşme.
14. **SQL genişlemesi.** GROUP BY, HAVING, DISTINCT, korelasyonsuz alt sorgu, CTE, CASE, LIKE, düzenli ifade, ClickBench ve CH-benCHmark'ın gerektirdiği fonksiyonlar, EXPLAIN.
15. **Kaynak sayaçları.** Sorgu başına işlemci, satır, bayt ve bellek ölçümü; sorgu belleği rezervasyonu.

**İşler: test ve yayın (hat C)**

16. **DuckDB diferansiyel koşucusu.** Analitik sorgular için karşılaştırma ölçütü.
17. **Yol eşdeğerliği testi.** Aynı sorgu iki yolda çalıştırılır ve sonuçlar karşılaştırılır.
18. **Simülasyon genişlemesi.** Dondurma sırasında çökme, dondurma ile eşzamanlı güncelleme, soğuk blok bozulması, bellek sınırına çarpma.
19. **Benchmark'lar.** ClickBench, CH-benCHmark sürücüsü, küçük makine karma yükü; sıkıştırma oranı karşılaştırması.
20. **Yayın hazırlığı.** Statik bağlı ikili ve Docker imajı, tek komutla kurulum, hızlı başlangıç belgesi, bilinen sınırlar listesi, ölçüm raporu.

**Çıkış kapısı**

- [ ] ClickBench'in 43 sorgusu DuckDB ile aynı sonucu veriyor.
- [ ] CH-benCHmark: analitik sorgular koşarken TPC-C tutarlılığı korunuyor; OLTP p99 gecikmesindeki artış ölçüldü ve yayımlandı.
- [ ] ClickBench sıcak toplam süresi aynı makinede ClickHouse'un en çok iki katı. Başa baş hedefi Faz 4'tedir.
- [ ] 2 vCPU / 2 GB makinede karma yük, bellek sınırı aşılmadan tamamlanıyor; aynı makinede PostgreSQL ve ClickHouse ikilisinin toplam belleğiyle karşılaştırma yayımlandı.
- [ ] Yol eşdeğerliği testi ve simülasyon on milyon tohumda temiz.
- [ ] Teknik önizleme yayımlandı.

**Kapsam dışı.** Maliyet tabanlı join sıralama, diske taşma, pencere fonksiyonları, gem'ler.

## Faz 4 · Optimizer, SQL genişliği, sağlamlaştırma (1 Ekim – 19 Kasım 2027)

Amaç: karmaşık sorgularda iyi plan üretmek, bellek sınırı altında büyük sorguları tamamlamak ve SQL yüzeyini beta düzeyine getirmek. Faz 5 ile paralel yürür; hat A ve B buradadır.

**İşler**

1. **Maliyet tabanlı join sıralama.** 12 ilişkiye kadar dinamik programlama, üstünde açgözlü yöntem; maliyet modeli.
2. **Kardinalite tahmini.** Histogram, en sık değerler, örnekleme; `ANALYZE` ve arka planda otomatik istatistik.
3. **Alt sorgu çözme.** Korelasyonlu alt sorguların join'e çevrilmesi; semi ve anti join; join'ler arası bloom filtresi aktarımı.
4. **Diske taşma.** Hash join, hash toplama ve sıralama için bölümleyerek taşma; `tmp/` yönetimi.
5. **SQL genişlemesi.** Pencere fonksiyonları, küme işlemleri, RETURNING, ON CONFLICT, görünümler, ALTER TABLE, yabancı anahtar, CHECK, JSON tipi ve işleçleri, diziler.
6. **Blok içi sıralama.** Tablo başına `CLUSTER BY` seçeneği: dondurucu satırları blok içinde seçilen anahtara göre sıralar; zone map budaması keskinleşir.
7. **Katalog yüzleri.** `sys` şeması, `information_schema`, sürücülerin sorguladığı `pg_catalog` alt kümesi.
8. **Gözlemlenebilirlik.** `EXPLAIN (ANALYZE, FORMAT JSON)`, yavaş sorgu günlüğü, Prometheus metrikleri, yapılandırılmış günlük.
9. **Yerel yedekleme.** Checkpoint ve WAL'dan tutarlı çevrimiçi yedek; `columnitectl backup` ve `columnitectl restore`.
10. **SQLancer.** Sonuç değiştiren optimizer hatalarının avı; bulunan her hata regresyon testine dönüşür.
11. **TPC-H.** 22 sorgunun doğruluğu ve ölçümü; plan regresyon paketi (her sorgunun planı ve süresi izlenir).
12. **Performans turu.** Profil temelli iyileştirme: ClickBench'te ClickHouse ile, TPC-C'de PostgreSQL ile fark kapatılır.

**Çıkış kapısı**

- [ ] TPC-H'nin 22 sorgusu ölçek 10'da DuckDB ile aynı sonucu veriyor; süreler DuckDB ve ClickHouse ile yan yana yayımlandı.
- [ ] ClickBench sıcak toplam süresi ClickHouse ile başa baş (yüzde 20 içinde). Tutmazsa fark ve nedeni yayımlanır.
- [ ] TPC-H ölçek 10, 4 GB bellek bütçesiyle tamamlanıyor; taşma yolu simülasyonda sınandı.
- [ ] SQLancer 72 saat boyunca yeni hata bulmadı.
- [ ] Yedekle ve geri yükle tatbikatı: yük altındayken alınan yedek, geri yüklendiğinde tutarlılık denetimlerinden geçiyor.
- [ ] `EXPLAIN` JSON şeması belgelendi ve sürümlendi.

**Kapsam dışı.** SERIALIZABLE, özyinelemeli CTE, MERGE, replikasyon.

## Faz 5 · Gem arayüzü ve analytics gem'i (18 Ekim – 17 Aralık 2027)

Amaç: gem sistemini çalışır hâle getirmek, ilk gem olarak analytics'i yayımlamak ve açık betaya çıkmak. Hat C arayüzü, hat B gem içeriğini üstlenir.

**İşler: gem altyapısı**

1. **`columnite-gem-api` v0.** `Gem` trait'i, manifest, `Registry`, `GemContext`; derleme zamanı gem kaydı.
2. **Yaşam döngüsü.** `INSTALL GEM`, `ENABLE GEM`, `DISABLE GEM`; `sys.gems`; veritabanı başına etkinleştirme; yetki onayı.
3. **WASM kademesi.** Wasmtime gömme, WIT dünyası, Arrow batch aktarımı, yakıt ve süre sınırı, bellek kotası, yetki modeli. Skaler, toplama ve tablo fonksiyonları.
4. **Geliştirici araçları.** `columnitectl gem new`, `build`, `test`, `package`; Rust SDK'sı ve makroları; örnek gem; gem yazım rehberi.
5. **Negatif testler.** Yetkisiz dosya ve ağ erişimi, sonsuz döngü, bellek taşması, bozuk batch; her biri yalnızca kendi sorgusunu düşürmeli.

**İşler: analytics gem'i**

6. **Yaklaşık toplamalar.** HyperLogLog, t-digest, en sık k değer; ara durumlar saklanabilir tip olarak.
7. **Zaman serisi yardımcıları.** `time_bucket`, boşluk doldurma, `first` ve `last`.
8. **Artımlı materialized view.** Önce yalnızca ekleme alan kaynak tablolarda toplama; ardından güncelleme ve silme için delta bakımı. Değişiklik dinleyicisi arayüzünün ilk kullanıcısı.
9. **Parquet ve nesne depolama.** Okuma ve yazma tablo fonksiyonları, `COPY ... (FORMAT parquet)`; S3 uyumlu istemci (imzalama, aralık okuma, çok parçalı yükleme, yeniden deneme) ve depolama bağlantısı tanımı; AWS S3, Cloudflare R2, Google Cloud Storage ve MinIO üzerinde dosya okuma ve yazma; HTTP kaynakları ağ yetkisiyle; CSV ve JSON şema çıkarımı.
10. **Yaşam döngüsü politikaları.** Satır yaşlandırma (TTL), eski blokların ZSTD ile arşivlenmesi.
11. **Örnekleme.** `TABLESAMPLE` ve örnek üstünden yaklaşık sorgu.
12. **ClickHouse takma adları.** Sık kullanılan toplama ve tarih fonksiyonlarının adları; ClickHouse'tan taşınan sorgular için.

**İşler: beta hazırlığı**

13. **Sürümler arası yol.** Dışa aktar ve geri yükle aracı; biçim sürümü denetimi.
14. **Güvenlik sağlamlaştırması.** Protokol çözücü, kimlik doğrulama, yetki ve gem sandbox'ı için bulanık test hedefleri ve negatif testler; cargo-audit ile bağımlılık taraması; SECURITY.md ve açık bildirim kanalı.
15. **Belgeler.** Kurulum, SQL başvurusu, lehçe farkları, işletim rehberi, gem rehberi, ölçüm raporları.
16. **Pilotlar.** Üç gerçek iş yükü; ilki, bugün PostgreSQL ve ClickHouse'u birlikte çalıştıran kendi projelerinden biri olmalı.

**Çıkış kapısı**

- [ ] WASM gem'i yetkisi olmadan dosyaya ve ağa erişemiyor; sonsuz döngü süre sınırıyla kesiliyor; kota aşımı yalnızca ilgili sorguyu düşürüyor.
- [ ] Materialized view sonucu, simülasyonda her commit'ten sonra tam yeniden hesaplamayla aynı.
- [ ] Parquet gidiş-dönüş testi DuckDB ile çapraz okumada temiz; aynı test CI'da MinIO üzerinde, elle koşularak S3, R2 ve Google Cloud Storage üzerinde geçiyor.
- [ ] Üç pilot 30 gün boyunca veri kaybı olmadan çalıştı.
- [ ] Protokol ve gem sandbox'ı bulanık testleri yedi gün boyunca çökme bulmadı; açık güvenlik bulgusu yok.
- [ ] Açık beta yayımlandı.

**Kapsam dışı.** Yerel gem kademesinin kararlı ABI'si, Iceberg, projeksiyonlar.

## Faz 6 · agent gem'i ve vector (3 Ocak – 31 Mart 2028)

Amaç: veritabanını AI agent'lerin güvenle kullanabileceği hâle getirmek: anında dallanma, sınırlandırılmış yürütme, makinece okunur şema ve vektör araması.

**İşler: çekirdek**

1. **Copy-on-write branch.** Sayfa eşleme ağacının kopyalanması, yazmada sayfa kopyalama, soğuk bloklar için referans sayımı, branch başına katalog ve zaman damgası hattı; `CREATE BRANCH`, `DROP BRANCH`.
2. **Zaman yolculuğu.** `AS OF` ile geçmiş anlık görüntü; saklama penceresi ve çöp toplamayla etkileşimi.
3. **Karşılaştırma ve birleştirme.** İki branch arasında şema ve veri farkı; çakışma yoksa birleştirme; çakışma raporu.
4. **Yerel indeks arayüzü.** Gem'lerin indeks yöntemi ekleyebilmesi için dar arayüz: kur, ekle, sil, ara, kalıcılık ve kurtarma kancaları.

**İşler: agent gem'i**

5. **MCP uç noktası.** Şemaları listele, tabloyu tarif et, sorgu çalıştır, planı açıkla, branch oluştur, sil ve karşılaştır. Role bağlı yetki; varsayılan salt okunur.
6. **Şema özeti.** Kolon açıklamaları (`COMMENT ON`), örnek değerler, kardinalite, anahtar ilişkileri; tek çağrıda, modelin bağlamına sığacak boyutta.
7. **Korkuluklar.** Rol başına satır, süre ve bayt bütçesi; çalıştırmadan maliyet tahmini; yıkıcı ifadeler için onay belirteci.
8. **Kuru çalıştırma.** Yazma ifadesini geçici branch'te yürüt, etkilenen satırların farkını döndür, branch'i at.
9. **Tekrar önbelleği.** Aynı anlık görüntüde tekrarlanan sorgu ve alt planların sonucunu paylaşma; anlık görüntü sürümüyle geçersiz kılma.
10. **Denetim günlüğü.** Agent kimliği, araç çağrısı, ifade, etkilenen satır sayısı.

**İşler: vector gem'i**

11. **Tip ve fonksiyonlar.** `vector(n)`, SIMD ile kosinüs, iç çarpım ve Öklid uzaklığı.
12. **HNSW indeksi.** Kurma, artımlı ekleme, silme, kalıcılık; filtreyi gezinme sırasında uygulama.
13. **Kuantizasyon.** RaBitQ ile sıkıştırılmış arama ve tam vektörle yeniden sıralama.
14. **Agent belleği şablonu.** Vektör benzerliği, zaman ve metin filtresini birleştiren geri çağırma fonksiyonu.

**Çıkış kapısı**

- [ ] Branch oluşturma süresi veritabanı boyutundan bağımsız: 1 GB ve 100 GB'ta ölçüldü, ikisi de bir saniyenin altında.
- [ ] Simülasyon: branch, çökme ve çöp toplama senaryolarında referans sayısı sızıntısı ve erken serbest bırakma yok.
- [ ] Bütçesini aşan agent sorgusu sınırda kesiliyor; kuru çalıştırma ana branch'te hiçbir değişiklik bırakmıyor.
- [ ] MCP uç noktası en az iki yaygın agent istemcisiyle uçtan uca sınandı.
- [ ] Vektör: recall ve sorgu hızı eğrisi pgvector ile aynı makinede ölçüldü ve yayımlandı.

**Kapsam dışı.** Disk tabanlı vektör indeksi (DiskANN tarzı), tam metin araması.

## Faz 7 · Operasyon ve servis hazırlığı (1 Şubat – 31 Mayıs 2028)

Amaç: motoru üretimde işletilebilir kılmak ve ileride kurulacak yönetilen servisin dayanacağı yetenekleri tamamlamak. Faz 6 ile paralel yürür; hat A ve C buradadır.

**İşler**

1. **Fiziksel replikasyon.** WAL akışıyla asenkron okuma replikası; ardından senkron commit seçeneği. Replikada "şu LSN'e kadar bekle" ile yazdığını okuma.
2. **Yük devretme.** Elle yükseltme (promote), eski birincilin yeniden katılması, bölünmüş beyin koruması için çit belirteci.
3. **Yedekleme ve soğuk katman.** Nesne depolamaya WAL arşivi ve temel yedek; belirli ana geri dönüş. Soğuk katman: tablo politikasıyla soğuk blokların nesne depolamaya taşınması, yerel disk önbelleği, blok dizinlerinin yerelde tutulması, referansı kalmayan uzak blokların gecikmeli silinmesi.
4. **Yönetim HTTP API'si v1.** Sağlık, yapılandırma, oturumlar, yedek, gem ve branch işlemleri; belirteçle kimlik doğrulama; varsayılan olarak yalnızca yerel arayüzde dinler.
5. **Çok veritabanı ve kaynak grupları.** Veritabanı başına işlemci ağırlığı, bellek payı, depolama ve bağlantı sınırı; zamanlayıcı ve bellek bütçesiyle bütünleşik.
6. **Ölçüm akışı.** `sys.metering` ve dışa olay akışı; faturalama birimlerinin tanımı (işlemci saniyesi, taranan bayt, depolanan bayt-saat).
7. **Sıfıra ölçekleme denemesi.** Boşta temiz kapanış, ilk bağlantıda açılış; soğuk başlangıç süresinin ölçümü ve iyileştirilmesi.
8. **Bekleyen veride şifreleme.** Sayfa, WAL ve soğuk blok düzeyinde; anahtar döndürme.
9. **Satır düzeyi güvenlik.** Politika tanımı ve planlayıcıya gömülmesi; abonelikler için ön koşul.
10. **Yerinde yükseltme.** Biçim geçiş çatısı; sürümler arası yükseltme testleri.
11. **Çok düğümlü simülasyon.** Ağ bölünmesi, gecikme, mesaj kaybı ve düğüm çökmesi altında replikasyon denetleyicileri.
12. **Paketleme.** deb ve rpm paketleri, systemd birimi, Kubernetes için Helm şeması.

**Çıkış kapısı**

- [ ] Çok düğümlü simülasyon: senkron modda onaylanmış hiçbir commit yük devretmede kaybolmuyor.
- [ ] Geri dönüş tatbikatı: rastgele seçilen bir ana dönüş, tutarlılık denetimlerinden geçiyor. Soğuk katmanı nesne depolamada olan tablo, yerel önbellek silindikten sonra eksiksiz okunuyor; yükleme sırasında çökme simülasyonda veri kaybettirmiyor.
- [ ] Ölçüm sayaçları ile işletim sisteminin ölçtüğü değerler arasındaki sapma yüzde 5'in altında.
- [ ] Boştaki veritabanının soğuk başlangıcı bir saniyenin altında.
- [ ] Bir kaynak grubundaki ağır sorgu, başka gruptaki OLTP gecikmesini belirlenen sınırın üstüne çıkarmıyor; ölçüm yayımlandı.
- [ ] Yerinde yükseltme, beta sürümünden bu sürüme veri kaybı olmadan çalışıyor.

**Kapsam dışı.** Otomatik yük devretme ve konsensüs, sharding, kontrol düzlemi.

## Faz 8 · realtime gem'i (3 Nisan – 31 Ağustos 2028)

Amaç: veritabanını çok oyunculu oyunların ve canlı uygulamaların arka ucu olarak kullanılabilir kılmak: istemciler sorgulara abone olur, oyun mantığı veritabanının içinde çalışır.

**İşler: çekirdek**

1. **Değişiklik akışı arayüzü.** Commit edilmiş satır değişikliklerinin önceki ve sonraki görüntüleriyle, commit sırasında, geri basınçlı akışı. analytics gem'inin materialized view'ları da buna taşınır.
2. **Bellek-içi tablolar.** Tablo başına dayanıklılık seçeneği: `wal` (tam), `async` (gecikmeli fsync), `none` (yalnızca bellek).

**İşler: realtime gem'i**

3. **Abonelik motoru, birinci aşama.** `SUBSCRIBE TO` ile tek tablo üstünde filtre ve projeksiyon; ilk sonuç ve ardından artımlı farklar.
4. **Yüklem indeksi.** Bir değişikliğin hangi abonelikleri etkilediğini abonelik sayısından bağımsız sürede bulma.
5. **Abonelik motoru, ikinci aşama.** Join içeren abonelikler; artımlı bakım.
6. **WebSocket ucu.** İkili çerçeve, kimlik belirteci, satır düzeyi güvenlikle abonelik yetkisi, geri basınç, yeniden bağlanmada kaldığı yerden devam.
7. **Reducer'lar.** Veritabanı içinde transaction olarak çalışan WASM yordamları; `CALL` ve zamanlayıcı (tick) ile tetikleme; saat ve rastgelelik sunucudan verilir, böylece yürütme deterministiktir.
8. **Uzamsal indeks.** Izgara ve R-ağacı; "yakınımdaki varlıklar" aboneliği için ilgi alanı yönetimi.
9. **İstemci SDK'ları.** TypeScript, Rust ve C# (Unity); tablo ve reducer tanımlarından tip güvenli kod üretimi; istemci tarafı önbellek.
10. **Yük testi düzeneği.** On binlerce eşzamanlı abone, tick başına gecikme bütçesi, bağlantı fırtınası.
11. **Örnek oyun.** Küçük, açık kaynak bir çok oyunculu demo: hareket, envanter, sohbet ve oyun içi ekonomi; aynı veritabanında oyuncu analitiği panosu.

**Çıkış kapısı**

- [ ] Abonelik tutarlılığı: simülasyonda her commit'ten sonra istemcinin birikmiş durumu, sorgunun tam sonucuna eşit.
- [ ] 10.000 eşzamanlı abonede değişikliğin istemciye ulaşma süresinin p99 değeri ölçüldü ve yayımlandı.
- [ ] Reducer determinizmi: aynı çağrı sırası her çalıştırmada aynı durumu üretiyor.
- [ ] Bağlantısı kopan istemci, yeniden bağlandığında hiçbir değişikliği kaçırmıyor ve yinelemiyor.
- [ ] Örnek oyun ve SDK'lar yayımlandı.

**Kapsam dışı.** Dünya paylaştırma (sharding), istemci tarafı tahmin ve geri sarma, ses ve medya.

## Faz 9 · 1.0, search, yönetilen servis ve GUI (3 Temmuz – 15 Aralık 2028)

Amaç: biçimleri ve arayüzleri dondurup 1.0'ı yayımlamak; yönetilen servisin ve GUI'nin ilk sürümlerini ayrı depolarda başlatmak.

**İşler: çekirdek**

1. **Biçim dondurma.** Sayfa, WAL, soğuk blok ve manifest biçimleri 1.0 olarak sabitlenir; uyumluluk sözü yazılı hâle gelir.
2. **Gem arayüzü 1.0.** WASM arayüzü ve yerel C ABI'si dondurulur; yerel gem'ler için imzalama ve doğrulama.
3. **SERIALIZABLE.** Okuma-yazma bağımlılıklarını izleyen serileştirilebilir snapshot isolation.
4. **JIT değerlendirmesi.** Vektörize motorun kaldığı yerde derlemenin kazancı ölçülür; kazanç anlamlıysa 1.x yol haritasına girer.
5. **Uzun süreli kararlılık.** Haftalarca süren karma yük testleri; bellek sızıntısı ve parçalanma izleme.
6. **Açık tutarlılık testleri.** Açık kaynak Jepsen çatısıyla yazılmış replikasyon ve izolasyon testleri depoda yayımlanır; herkes yeniden koşabilir.

**İşler: search gem'i**

7. **Tam metin indeksi.** Tantivy üstünde BM25 ters indeks; transaction ve kurtarmayla bütünleşme.
8. **Hibrit arama.** Metin ve vektör sonuçlarının sıra birleştirmesi (RRF); tek sorguda filtre, metin ve vektör.
9. **Disk tabanlı vektör indeksi.** Belleğe sığmayan koleksiyonlar için DiskANN tarzı graf.

**İşler: servis ve GUI (ayrı depolar)**

10. **Kontrol düzlemi alfa.** Veritabanı oluşturma ve silme, boşta kapatma ve bağlantıda açma, yedek zamanlama, ölçümden faturaya akış.
11. **Fiyat modeli.** Kullandıkça öde birimleri: işlemci süresi, depolama, taranan veri; küçük projeler için ücretsiz kota.
12. **GUI alfa.** Sorgu düzenleyici, şema gezgini, plan görselleştirme, branch ve fark görünümü, gem yönetimi. Yalnızca wire protokolü, `sys` şeması, yönetim API'si ve JSON planı kullanır.

**Çıkış kapısı**

- [ ] 90 gün boyunca veri kaybına veya yanlış sonuca yol açan açık hata yok.
- [ ] Açık betadan 1.0'a yerinde yükseltme test edildi.
- [ ] Jepsen testleri temiz; test kodu ve sonuçları yayımlandı.
- [ ] Dört gem (analytics, agent ve vector, realtime, search) 1.0 arayüzüne karşı derleniyor ve test paketleri geçiyor.
- [ ] Belgeler eksiksiz: SQL başvurusu, işletim, gem yazımı, biçim belgeleri, yükseltme rehberi.
- [ ] 1.0 yayımlandı.

**1.0 sonrası adaylar.** Otomatik yük devretme, Azure Blob Storage arka ucu, Iceberg okuma ve yazma, özyinelemeli CTE ve MERGE, projeksiyonlar, GUI ve servisin genel kullanıma açılması.
