use crate::config::Config;
use crate::db::Db;
use crate::deep;
use crate::embed::Embedder;
use crate::error::Result;
use crate::llm::LlmClient;
use crate::models::{DeepStatus, LinkStatus, User};
use crate::normalize::normalize_url;
use crate::pipeline;
use crate::queue::{self, Job, Queue};
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

/// El "reaper" s'omet una passada si hi ha com a mínim aquest nombre de links
/// pendents (shallow) encara per processar: donem prioritat al contingut NOU
/// (notícies dels feeds) per sobre del reintent de feina vella fallida.
const REAPER_SKIP_PENDING_THRESHOLD: i64 = 32;

/// Estat compartit per API, CLI i Bot.
#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub cfg: Arc<Config>,
    pub http: reqwest::Client,
    pub llm: Option<Arc<LlmClient>>,
    pub embedder: Option<Arc<Embedder>>,
    pub queue: Queue,
    /// Avisos d'admin via Telegram (None si no configurat).
    pub notifier: Option<Arc<crate::telegram::Notifier>>,
    /// Senyal: el contingut web ha canviat i cal regenerar/desplegar.
    pub web_dirty: Arc<tokio::sync::Notify>,
}

pub struct ReportOutcome {
    pub link_id: Uuid,
    pub is_new: bool,
    pub added_reporter: bool,
    /// El link cal (re)processar-lo. El caller decideix com (cua vs síncron).
    pub needs_processing: bool,
}

impl AppState {
    /// Construeix l'estat i retorna també el Receiver de la cua, que el
    /// dispatcher (`queue::run`) ha de consumir (només quan hi ha workers, ex. `serve`).
    pub fn new(db: Db, cfg: Config) -> Result<(Self, mpsc::Receiver<Job>)> {
        let http = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .timeout(std::time::Duration::from_secs(10))
            .build()?;
        let llm = pipeline::build_llm(&cfg, http.clone());
        let embedder = crate::embed::build(&cfg.embed, http.clone())?.map(Arc::new);
        let notifier =
            crate::telegram::Notifier::build(&cfg.telegram_bot_token, cfg.admin_chat_id).map(Arc::new);
        let (queue, rx) = queue::start();
        let state = Self {
            db,
            cfg: Arc::new(cfg),
            http,
            llm,
            embedder,
            queue,
            notifier,
            web_dirty: Arc::new(tokio::sync::Notify::new()),
        };
        Ok((state, rx))
    }

    /// Logica de recepció + deduplicació + co-reporting.
    /// NO processa: retorna `needs_processing` perquè el caller decideixi
    /// (API => encua a la cua, CLI => síncron inline).
    pub async fn report_link(&self, user: &User, raw_url: &str) -> Result<ReportOutcome> {
        let url = normalize_url(raw_url)?;

        // Blocklist: rebutja URLs que facin match amb algun patró (regex).
        if let Some(pat) = self.blocklist_match(&url).await {
            return Err(crate::error::AppError::Blocked(pat));
        }

        if let Some(existing) = self.db.link_by_url(&url).await? {
            // Co-report: afegeix reporter + report.
            let added = self.db.add_co_reporter(existing.id, user.id).await?;
            self.db.add_report(existing.id, user.id).await?;

            let needs = matches!(existing.status, LinkStatus::Pending | LinkStatus::Failed);
            if needs {
                // Un humà el torna a reportar: permet reintentar-lo encara que
                // abans hagués quedat marcat com a fallada permanent.
                self.db.set_permanent_failure(existing.id, false).await?;
            }
            return Ok(ReportOutcome {
                link_id: existing.id,
                is_new: false,
                added_reporter: added,
                needs_processing: needs,
            });
        }

        // Link nou.
        let link = self.db.create_link(&url, user.id).await?;
        self.db.add_report(link.id, user.id).await?;

        Ok(ReportOutcome {
            link_id: link.id,
            is_new: true,
            added_reporter: true,
            needs_processing: true,
        })
    }

    /// Retorna el primer patró de la blocklist que fa match amb la URL, si n'hi
    /// ha cap. Els patrons són regex; els invàlids es registren i s'ignoren.
    async fn blocklist_match(&self, url: &str) -> Option<String> {
        let patterns = match self.db.blocklist_patterns().await {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return None,
            Err(e) => {
                tracing::warn!(error = %e, "blocklist: lectura fallida");
                return None;
            }
        };
        for pat in patterns {
            match regex::Regex::new(&pat) {
                Ok(re) if re.is_match(url) => return Some(pat),
                Ok(_) => {}
                Err(e) => tracing::warn!(pattern = %pat, error = %e, "blocklist: regex invàlid"),
            }
        }
        None
    }

    /// Encua la primera passada (shallow) a la cua de workers.
    pub fn enqueue(&self, link_id: Uuid) {
        self.queue.shallow(link_id);
    }

    /// Envia un avís d'admin si hi ha notifier configurat (best-effort).
    pub async fn notify(&self, text: &str) {
        if let Some(n) = &self.notifier {
            n.send(text).await;
        }
    }

    /// Avís d'error amb botons per esborrar o reintentar el link.
    pub async fn notify_error(&self, text: &str, link_id: Uuid) {
        if let Some(n) = &self.notifier {
            n.send_error(text, link_id).await;
        }
    }

    /// Bloqueja el link: afegeix la seva URL (exacta) a la blocklist i
    /// l'esborra. Retorna false si el link ja no existeix.
    pub async fn block_link(&self, link_id: Uuid) -> Result<bool> {
        let Some(link) = self.db.link_by_id(link_id).await? else {
            return Ok(false);
        };
        let pattern = format!("^{}$", regex::escape(&link.url));
        // Un patró duplicat (ja bloquejat) no ha d'impedir l'esborrat.
        if let Err(e) = self.db.add_block(&pattern, Some("via telegram")).await {
            tracing::warn!(error = %e, %pattern, "block_link: add_block (potser duplicat)");
        }
        self.db.delete_link(link_id).await?;
        Ok(true)
    }

    /// Reencua un link: torna l'estat a Pending i el posa a la cua shallow.
    pub async fn retry_link(&self, link_id: Uuid) -> Result<()> {
        self.db.set_permanent_failure(link_id, false).await?;
        self.db.set_link_status(link_id, LinkStatus::Pending).await?;
        self.enqueue(link_id);
        Ok(())
    }

    /// Re-encua tota la feina pendent de la DB (recovery en arrencar).
    pub async fn recover(&self) -> Result<()> {
        let shallow = self.db.pending_shallow_ids().await?;
        let deep = self.db.pending_deep_ids().await?;
        for id in &shallow {
            self.queue.shallow(*id);
        }
        for id in &deep {
            self.queue.deep(*id);
        }
        if !shallow.is_empty() || !deep.is_empty() {
            tracing::info!(shallow = shallow.len(), deep = deep.len(), "recovered pending jobs");
        }
        self.exclude_blocklisted_failures().await?;
        Ok(())
    }

    /// Exclou del reaper els links fallits que ja són a la blocklist (patrons
    /// regex): no té sentit reintentar-los. S'executa a l'arrencada; els nous
    /// bloquejos automàtics ja marquen el link en el moment.
    pub async fn exclude_blocklisted_failures(&self) -> Result<usize> {
        let patterns = self.db.blocklist_patterns().await?;
        if patterns.is_empty() {
            return Ok(0);
        }
        let regexes: Vec<regex::Regex> = patterns
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect();
        if regexes.is_empty() {
            return Ok(0);
        }
        let candidates = self.db.failed_links_urls().await?;
        let mut n = 0usize;
        for (id, url) in candidates {
            if regexes.iter().any(|re| re.is_match(&url)) {
                self.db.set_permanent_failure(id, true).await?;
                n += 1;
            }
        }
        if n > 0 {
            tracing::info!(n, "blocklist: links fallits exclosos del reaper");
        }
        Ok(n)
    }

    /// Drenatge gradual: re-encua fins a `limit` links fallits (els més antics
    /// primer), repartits entre shallow i deep. El rate limiter i el circuit
    /// breaker del LLM garanteixen que no es produeixi cap allau al model.
    /// Retorna quants s'han re-encuat.
    pub async fn retry_failed_batch(&self, limit: i64) -> Result<usize> {
        if limit <= 0 {
            return Ok(0);
        }
        // PRIORITAT AL CONTINGUT NOU: si hi ha força links pendents (notícies
        // fresques encara sense processar), no hi barregem feina vella del reaper
        // perquè no els robi la cua (evita que el ticker/overlay es quedi enrere).
        let pending = self.db.pending_shallow_count().await?;
        if pending >= REAPER_SKIP_PENDING_THRESHOLD {
            tracing::debug!(pending, "reaper: s'omet per prioritat (contingut nou pendent)");
            return Ok(0);
        }
        // Repartim el llindar entre shallow i deep (la meitat cadascun).
        let each = (limit / 2).max(1);
        let shallow = self.db.oldest_failed_shallow_ids(each).await?;
        let deep = self.db.oldest_failed_deep_ids(each).await?;
        let mut n = 0usize;
        for id in &shallow {
            self.queue.shallow(*id);
            n += 1;
        }
        for id in &deep {
            // Marca'l com a pendent ABANS d'encuar-lo: mentre el job espera a la
            // cua no ha de tornar a sortir a `oldest_failed_deep_ids` (si no, el
            // reaper el re-encua cada minut i la cua creix tota sola).
            if let Err(e) = self.db.set_deep_status(*id, DeepStatus::Pending).await {
                tracing::warn!(link_id = %id, error = %e, "reaper: no s'ha pogut marcar el deep com a pendent");
            }
            self.queue.deep(*id);
            n += 1;
        }
        if n > 0 {
            tracing::info!(n, shallow = shallow.len(), deep = deep.len(), "reaper: reencuats links fallits (drenatge gradual)");
        }
        Ok(n)
    }

    /// Backfill d'embeddings: genera'ls per a tots els links `done` que en
    /// manquin. Retorna (generats, total_pendents). No-op sense LLM.
    pub async fn reindex_embeddings(&self) -> Result<(usize, usize)> {
        let Some(emb) = self.embedder.as_deref() else {
            return Ok((0, 0));
        };
        let ids = self.db.missing_embedding_ids().await?;
        let total = ids.len();
        let mut done = 0usize;
        for id in ids {
            if let Some(l) = self.db.link_by_id(id).await? {
                let text = format!(
                    "{}\n{}\n{}",
                    l.title.unwrap_or_default(),
                    l.summary.unwrap_or_default(),
                    l.tags.join(" ")
                );
                match pipeline::embed_and_store(&self.db, emb, id, &text).await {
                    Ok(_) => done += 1,
                    Err(e) => tracing::warn!(%id, error = %e, "reindex embed failed"),
                }
            }
        }
        Ok((done, total))
    }

    /// Backfill d'imatges: re-baixa la pàgina dels links processats sense
    /// imatge i n'extreu og:image / primera imatge (sense re-analitzar res).
    /// Retorna (imatges obtingudes, links sense imatge comprovats).
    pub async fn backfill_images(&self, limit: i64) -> Result<(usize, usize)> {
        let ids = self.db.all_link_ids(limit).await?;
        let (mut updated, mut checked) = (0usize, 0usize);
        for id in ids {
            let Ok(Some(l)) = self.db.link_by_id(id).await else {
                continue;
            };
            if l.image_url.is_some() {
                continue; // ja en té
            }
            checked += 1;
            // Els tuits no es poden llegir amb un GET (mur de login): la imatge
            // surt de la fitxa pública de fxtwitter.
            let img = if crate::social::is_twitter_url(&l.url) {
                crate::social::fetch_tweet_info(&self.http, &l.url)
                    .await
                    .and_then(|i| i.image())
            } else {
                match crate::pipeline::fetch(&self.http, &self.cfg, &l.url).await {
                    Ok(html) => crate::pipeline::parse(&html).image,
                    Err(e) => {
                        tracing::info!(%id, error = %e, "backfill imatge: fetch fallit");
                        None
                    }
                }
            };
            if let Some(img) = img {
                match self.db.set_link_image(id, Some(&img)).await {
                    Ok(()) => {
                        tracing::info!(%id, url = %l.url, "imatge obtinguda");
                        updated += 1;
                    }
                    Err(e) => tracing::warn!(%id, error = %e, "desar imatge fallit"),
                }
            }
        }
        Ok((updated, checked))
    }

    /// Baixa i desa LOCALMENT (IMAGES_DIR) la imatge dels links que ja tenen
    /// `image_url` però encara no `image_file` (p.ex. els processats abans
    /// d'aquesta funció). Retorna (desades, links comprovats).
    pub async fn cache_images(&self, limit: i64) -> Result<(usize, usize)> {
        let ids = self.db.all_link_ids(limit).await?;
        let (mut cached, mut checked) = (0usize, 0usize);
        for id in ids {
            let Ok(Some(l)) = self.db.link_by_id(id).await else {
                continue;
            };
            if l.image_file.is_some() {
                continue; // ja en té còpia local
            }
            let Some(url) = l.image_url else {
                continue; // tampoc hi ha imatge remota
            };
            checked += 1;
            match crate::pipeline::cache_link_image(&self.db, &self.cfg, &self.http, id, &url).await {
                Ok(Some(_)) => {
                    tracing::info!(%id, %url, "còpia local d'imatge generada");
                    cached += 1;
                }
                Ok(None) => {} // no era una imatge
                Err(e) => tracing::warn!(%id, error = %e, "cache imatge fallit"),
            }
        }
        Ok((cached, checked))
    }

    /// Backfill de l'anàlisi profunda dels tuits de X/Twitter ja processats
    /// abans d'habilitar-ne el deep: els torna a passar (fitxa del twitt +
    /// resum en català). Retorna (fets, candidats).
    pub async fn backfill_deep(&self, limit: i64) -> Result<(usize, usize)> {
        let ids = self.db.social_deep_pending_ids(limit).await?;
        let total = ids.len();
        let llm = self.llm.as_deref();
        let mut done = 0usize;
        for id in ids {
            if let Err(e) = self.db.set_deep_status(id, DeepStatus::Pending).await {
                tracing::warn!(%id, error = %e, "backfill deep: set_deep_status fallit");
                continue;
            }
            match deep::process_deep(&self.db, &self.cfg, &self.http, llm, id).await {
                Ok(()) => done += 1,
                Err(e) => tracing::warn!(%id, error = %e, "backfill deep fallit"),
            }
        }
        Ok((done, total))
    }

    /// Processament complet inline (shallow + deep) — usat per la CLI, que no
    /// té workers en marxa. Espera fins acabar.
    pub async fn process_full(&self, link_id: Uuid) -> Result<()> {
        let llm = self.llm.as_deref();
        let embedder = self.embedder.as_deref();
        pipeline::process_link(&self.db, &self.cfg, &self.http, llm, embedder, link_id).await?;

        if let Some(link) = self.db.link_by_id(link_id).await? {
            if link.deep_applicable() {
                self.db.set_deep_status(link_id, DeepStatus::Pending).await?;
                deep::process_deep(&self.db, &self.cfg, &self.http, llm, link_id).await?;
            }
        }
        Ok(())
    }
}
