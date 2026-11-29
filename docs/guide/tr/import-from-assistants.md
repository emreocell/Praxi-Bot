# Diğer asistanlardan içe aktarma

Praxi, Claude, Cursor, VS Code, Codex, OpenClaw, Hermes ya da seçtiğin bir
klasördeki mevcut kurulumları okuyabilir ve güvenli olanları Praxi'ye kopyalar
(tarama sırasında hiçbir şey ağa gönderilmez).

## İçe aktarma ekranını aç

- **Ayarlar → Genel → Başlangıç ve kısayollar → Diğer asistanlardan içe
  aktar** kartı (**Kurulumları ara**).
- İlk çalıştırma sihirbazı: erken bir adımdaki bağlantı.
- **Yeni bot → Dosyadan içe aktar** tek bir dışa aktarılmış profili alır; bkz.
  [Botlar ve profiller](bots-and-profiles.md).

Ekran neyi okuduğunu anlatır, hangi uygulamaları bulduğunu gösterir ve neyi
getireceğini işaretlemeni sağlar. **İçe aktar** seçimleri yerel daemon üzerinden
uygular; `bot import detect` ve `bot import run` aynı işi terminalden yapar
(bkz. [`bot import`](cli-reference.md#bot-import)).

Praxi, sormadan botların veya anahtarların üzerine yazmaz. Sırlar, taşımayı
seçmediğin sürece diğer uygulamanın deposunda kalabilir.

## Terminalden (`bot import`)

`bot import detect`, **senin** ana klasörünü (komutu çalıştıran sürecin `HOME`
değeri) tarar ve hiçbir şey yazmaz. `bot import run` aynı tür önizlemeyi gösterir;
`--yes` ise içe aktarmayı **daemon üzerinden** yapar ve daemon **kendi
kullanıcısının** ana klasörünü tarar (sunucuda: SSH ile girdiğin kullanıcı değil,
`praxi`). `--server` yalnızca eşleşmiş sunucunun dosyalarını kastettiğinde kullan.
Onaylamadan önce önizlemedeki yolları karşılaştır.

Önizleme gizli değerlerin gizli bilgi deposuna gideceğini söyleyebilir. Bu, terminalde
her değeri tek tek onayladığında ya da `--yes` ile birlikte **`--move-secrets`**
verdiğinde olur. Betikte (TTY yok) MCP yapılandırmalarındaki sırlar `--move-secrets`
olmadan dışarıda kalır; komut neyin atlandığını listeler.

İçe aktarılan MCP sunucuları **kapalı** gelir. Sohbetler, oturum açma bilgileri ve
API anahtarları asla kopyalanmaz. Düşük riskten yüksek not alan beceriler atlanır;
bkz. [`bot import`](cli-reference.md#bot-import).