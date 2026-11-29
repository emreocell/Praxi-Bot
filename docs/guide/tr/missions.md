# Görevler: tek büyük iş, ara onay olmadan

**Görev** (mission), tek bir büyük işi uzun süre boyunca, sen araya girmeden bitirmek içindir. İş, daemon'un
veritabanında tutulan bir madde listesi olur (siteler, müşteri adayları, belgeler). Bot listeyi **oturumlar**
halinde (sıradan çalışmalar) ilerletir; her oturum, listeden çıkarılan kısa bir özetle başlar. Bu yüzden
yeniden başlatma, çökme ya da dolan bağlam işi bozmaz. Soruları bot en başta **bir kez** sorar; sonrasını
kendi karar verir ve son raporda anlatır. Bot **Tam** (Full) seviyede olmalıdır.

Tam rehber için İngilizce metne de bak: [Missions (EN)](../missions.md).

## Masaüstünden başlat, bak, iptal et

* **Başlat:** botun sohbetine `/mission` (Türkçe `/görev`) ve ardından işi yaz, örneğin
  `/mission Şu 20 dizin sitesine kaydol ve hangilerinin olduğunu raporla`. Onay sorulmaz: komutu yazman onaydır.
  Bot Tam seviyede değilse sohbet nedenini söyler.
* **Bak:** sohbette bir görev kartı görünür (başlık, durum, ilerleme çubuğu). Botun **Etkinlik** sekmesi görevleri
  tek satırda listeler (örneğin "7/15"); bir satıra tıklayınca görevin kendi sohbeti açılır.
* **Duraklat / devam et / durdur:** kartta ve görev sohbetinin üstünde **Duraklat**, **Devam** ve **Durdur** var.
  Durdurunca çalışan oturum kesilir ve rapor yazılır. Senden bir şey bekleyen maddeler tek listede toplanır;
  her biri için yanıt yazıp (ya da atlayıp) tek düğmeyle gönderirsin.

## API ile başlat, bak, iptal et

Aynı işlemler yerel HTTP API'sinde (`/v1/missions`) da vardır. Görevler yalnızca sahibe aittir: her çağrıda hem
`Authorization: Bearer <api-token>` hem de `x-praxi-owner-key: <owner-key>` başlığını gönder; yalnızca
token ile çağrı reddedilir (bkz. [REST API'leri](rest-apis.md)).

| Ne | Çağrı |
| --- | --- |
| Başlat | `POST /v1/missions`, gövde `{"bot_id": "<id>", "goal": "<işi kendi sözlerinle yaz>"}`. İsteğe bağlı: `title`, `target_done`, `budgets`. Bot Tam seviyede değilse çağrı nedenini söyleyerek reddedilir. |
| Listele | `GET /v1/missions`; `?state=active` çalışan, bekleyen, duraklatılmış ve takılmış olanları, `?bot_id=<id>` tek botunkini getirir. |
| Birine bak | `GET /v1/missions/<id>`: görev (durum ve nedeni, ilerleme, bütçeler, harcama), tüm maddeler, senden bir şey bekleyen maddeler ve bittiyse ya da takıldıysa rapor (`digest`). |
| Duraklat / devam | `POST /v1/missions/<id>/pause`, `POST /v1/missions/<id>/resume`. |
| İptal | `POST /v1/missions/<id>/cancel`: çalışan oturum durdurulur ve rapor yazılır. |
| Bekleyen maddeleri yanıtla | `POST /v1/missions/<id>/answers`, gövde `{"answers": [{"key": "<madde>", "answer": "<metin>"}]}`. Yanıta asla kod ya da parola yazma. |

Hatalı bir istek, neyi düzeltmen gerektiğini söyleyen cümleyle standart JSON hata olarak döner. Henüz
`bot missions` komutu yok; uygulamayı, API'yi ya da sohbet komutlarını kullan.

## Ne zaman biter

Görev; hedef karşılanınca, yalnızca senden bir şey bekleyen maddeler kalınca, bütçe (oturum, model çağrısı,
süre, isteğe bağlı harcama sınırı) dolunca ya da dört oturum üst üste ilerleme olmayınca durur. Kendi CLI
araçlarıyla çalışan bir bot (**yerel araçlar** motoru) listeye yazamaz: böyle bir oturum kendiliğinden bitince
son yanıtı tek bir bitmiş madde olarak kaydedilir; iş sayılır, görev tamamlanır ve rapor o yanıtı aktarır.
Bittiğinde ya da takıldığında görevin kendi sohbetine bir rapor yazılır ve bildirim olarak sana ulaşır.

## Bir postayı, zamanlayıcıyı veya webhook'u beklemek

Bir madde hemen devam edemezse bot `mission_wait` ile park eder. Görevi uyandırabilecek kaynaklar:

* **Zamanlayıcı** (`after_seconds`, 30 saniye ile 7 gün arası).
* **Yinelenen program** (`every`: örneğin `FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR` biçiminde RFC 5545 `RRULE`; isteğe bağlı IANA saat dilimi ile yerel saat ve yaz/kış saati uygulanır). Her oluşum görevi uyandırır; seri bitene kadar bekleme kayıtlı kalır.
* **Biten yardımcı çalışması** (`child_run`: aynı görev oturumunda başlatılan `spawn_subagent` çalışması). Yardımcının son metni webhook gövdesi gibi güvenilmeyen veri olarak sonraki özette gelir.
* **Botun kendi gelen kutusundaki posta** (alan, konu veya anahtar kelime filtresi).
* **Webhook** (sahibin bu bot için oluşturduğu gelen webhook).

Beklemeler veritabanında saklanır; daemon kapansa bile kayıt kalır.

## Bu sürümün sınırları

Bugün çalışanlar arasında zamanlayıcı, posta, webhook, **yinelenen uyandırma** ve **yardımcı çalışması bitince uyandırma** da var. **Henüz yok:** posta yanıtı sınıflandırması (bounce, STOP), görev başına ayrı izin kapsamı, dışa ulaşım hızı ve opt-out kuralları ile yardımcı botlar için alt görevler.