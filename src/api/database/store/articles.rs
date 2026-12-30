use super::{Result, Store};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Article {
    origin: String,
    sort: String,
    title: String,
    link: String,
    pub_date: Option<String>,
    description: Option<String>,
    content: Option<String>,
    image: Option<String>,
    group: String,
    read: bool,
    variable: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    origin: String,
    sort: String,
    after: Option<i64>,
    now: i64,
    paged: bool,
    next: Option<String>,
    items: Vec<Article>,
}

fn blank(text: &str) -> bool {
    text.encode_utf16()
        .all(funread_app_core::codec::unicode_space)
}

impl Store {
    pub(super) fn history_article(&self, input: &[u8]) -> Result<Vec<u8>> {
        let (link,): (String,) = serde_json::from_slice(input)?;
        // Android's history only stores a link. Never guess which source owns a shared link.
        let mut stmt = self.db.prepare_cached(
            "WITH candidates AS (
                 SELECT origin,sort,title,link,pubDate,description,content,image,[group],variable,1 AS starred
                 FROM rssStars WHERE link=?1
                 UNION ALL
                 SELECT origin,sort,title,link,pubDate,description,content,image,[group],variable,0
                 FROM rssArticles WHERE link=?1
             )
             SELECT * FROM candidates WHERE (SELECT count(DISTINCT origin) FROM candidates)=1
             ORDER BY starred DESC LIMIT 1",
        )?;
        Self::read_rows(&mut stmt, [link], true)
    }

    pub(crate) fn article_rows(&self, origin: &str, sort: &str) -> Result<String> {
        let mut stmt = self
            .db
            .prepare_cached(&self.catalog.queries["RssArticle.list"])?;
        let rows = stmt
            .query_map((origin, sort), |row| {
                Ok(json!({
                    "origin": origin,
                    "link": row.get::<_,String>("link")?,
                    "title": row.get::<_,String>("title")?,
                    "date": row.get::<_,Option<String>>("pubDate")?.unwrap_or_default(),
                    "image": row.get::<_,Option<String>>("image")?.filter(|s| !blank(s)),
                    "read": row.get::<_,bool>("read")?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_string(&rows)?)
    }

    pub(super) fn save_articles(&self, input: &[u8]) -> Result<Vec<u8>> {
        let page: Page = serde_json::from_slice(input)?;
        let sql = &self.catalog.queries;
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        let mut existing = self.db.prepare_cached(
            "SELECT pubDate, variable, description, title, content FROM rssArticles WHERE origin=? AND link=?",
        )?;
        for mut row in page.items {
            if blank(&row.link) || !seen.insert(row.link.clone()) {
                continue;
            }
            if row.origin != page.origin || row.sort != page.sort {
                return Err("文章与订阅分类不匹配".into());
            }
            let saved = existing
                .query_row((&row.origin, &row.link), |old| {
                    let date: Option<String> = old.get(0)?;
                    let variable: Option<String> = old.get(1)?;
                    if page.after.is_none() && date == row.pub_date && variable == row.variable {
                        let description: Option<String> = old.get(2)?;
                        if row.description.as_deref().is_none_or(blank) {
                            row.description.clone_from(&description);
                        }
                        if row.content.as_deref().is_none_or(blank)
                            && row.description == description
                            && row.title == old.get::<_, String>(3)?
                        {
                            row.content = old.get(4)?;
                        }
                    }
                    Ok(())
                })
                .optional()?;
            if page.after.is_none() || saved.is_none() {
                fresh.push(row);
            }
        }
        let category = (&page.origin, &page.sort);
        if page.after.is_none() && page.paged {
            self.db.execute(&sql["RssArticle.deleteSort"], category)?;
        }
        let mut order = match page.after {
            Some(order) => order,
            None => {
                let latest: Option<i64> =
                    self.db
                        .query_row(&sql["RssArticle.newestOrder"], category, |r| r.get(0))?;
                page.now.max(
                    latest
                        .unwrap_or(0)
                        .checked_add(fresh.len() as i64)
                        .ok_or("Invalid article order")?,
                )
            }
        };
        let next = page
            .next
            .filter(|s| page.paged && !fresh.is_empty() && !blank(s));
        let mut insert = self.db.prepare_cached(&sql["rssArticles.insert"])?;
        for row in fresh {
            insert.execute(params![
                row.origin,
                row.sort,
                row.title,
                order,
                row.link,
                row.pub_date,
                row.description,
                row.content,
                row.image,
                row.group,
                row.read,
                row.variable
            ])?;
            order = order.checked_sub(1).ok_or("Invalid article order")?;
        }
        Ok(serde_json::to_vec(&(order, next))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_refresh_preserves_matching_bodies_and_favorites_after_clear() -> Result<()> {
        let mut s = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        s.db.execute_batch(
            "INSERT INTO rssSources(sourceUrl,sourceName,sourceIcon,enabled,singleUrl,articleStyle,lastUpdateTime)
             VALUES ('feed','Feed','',1,0,0,10)",
        )?;
        let page = |title: &str, description: &str, content: &str| {
            serde_json::to_vec(&json!({
                "origin":"feed","revision":10,"sort":"s","now":10,"paged":true,
                "items":[{"origin":"feed","sort":"s","link":"a","read":false,
                "group":"Reading","description":description,"title":title,"content":content}]
            }))
        };
        let body = |store: &Store| {
            store
                .db
                .query_row("SELECT content FROM rssArticles", [], |row| {
                    row.get::<_, String>(0)
                })
        };
        s.application("subscribe", &page("A", "preview", "")?)?;
        s.application("articleContent", br#"["feed","a",10,"saved"]"#)?;
        s.application("subscribe", &page("A", "preview", "")?)?;
        assert_eq!(body(&s)?, "saved");
        s.application("subscribe", &page("A", "preview", "new")?)?;
        assert_eq!(body(&s)?, "new");
        s.application("subscribe", &page("A", "changed", "")?)?;
        assert_eq!(body(&s)?, "");
        s.application("articleContent", br#"["feed","a",10,"saved"]"#)?;
        s.application("subscribe", &page("B", "changed", "")?)?;
        assert_eq!(body(&s)?, "");
        s.application("starArticle", br#"["feed","a",123]"#)?;
        let history = |s: &Store| -> Result<serde_json::Value> {
            Ok(serde_json::from_slice(&s.history_article(br#"["a"]"#)?)?)
        };
        assert_eq!(history(&s)?[1][8], "Reading");
        s.application(
            "editFavorite",
            br#"["favorite","new group",124,"feed","a"]"#,
        )?;
        assert_eq!(history(&s)?[1][2], "favorite");
        s.application("clearArticles", br#"["feed",10,0]"#)?;
        s.application("articleContent", br#"["feed","a",10,"refreshed"]"#)?;
        assert!(
            s.application("articleContent", br#"["feed","a",9,"stale"]"#)
                .is_err()
        );
        assert_eq!(history(&s)?[1][6], "refreshed");
        s.application("saveVariable", br#"["feed","","today"]"#)?;
        assert!(
            s.application("articleContent", br#"["feed","a",10,"stale",null,""]"#)
                .is_err()
        );
        let mut stale: serde_json::Value = serde_json::from_slice(&page("A", "old", "")?)?;
        stale["sourceVariable"] = json!("");
        assert!(
            s.application("subscribe", &serde_json::to_vec(&stale)?)
                .is_err()
        );
        assert_eq!(history(&s)?[1][6], "refreshed");
        s.db.execute_batch(
            "INSERT INTO rssArticles(origin,sort,title,link,[order],read)
             VALUES ('other','s','ambiguous','a',9,0)",
        )?;
        assert_eq!(history(&s)?.as_array().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn page_merge_preserves_cached_bodies_only_for_unchanged_articles() -> Result<()> {
        let mut s = Store::open(":memory:", false, "zh_CN", str::cmp)?;
        s.db.execute_batch("INSERT INTO rssArticles(origin,sort,title,link,[order],read,description,variable)
            VALUES('feed','s','stale','A',9,0,'keep',NULL),('feed','s','old','B',8,0,'drop','changed'),
            ('feed','s','gone','D',7,0,NULL,NULL),('feed','other','other','Z',1,0,NULL,NULL);
            INSERT INTO rssReadRecords(record,read) VALUES ('A',1)")?;
        let row = |key: &str| json!({"origin":"feed","sort":"s","title":key,"link":key,"group":"","read":false,"image":"　"});
        let page = |items: serde_json::Value, after: Option<i64>| {
            json!(["feed", "s", after, 100, true, "page", items]).to_string()
        };
        s.call("begin", "", &[])?;
        let first = page(json!([row("A"), row("A"), row(" "), row("B")]), None);
        assert_eq!(
            s.call("rules", "saveArticles", first.as_bytes())?,
            br#"[98,"page"]"#
        );
        let next = page(json!([row("A"), row("C"), row("B")]), Some(98));
        assert_eq!(
            s.call("rules", "saveArticles", next.as_bytes())?,
            br#"[97,"page"]"#
        );
        let last = page(json!([row("C")]), Some(97));
        assert_eq!(
            s.call("rules", "saveArticles", last.as_bytes())?,
            b"[97,null]"
        );
        s.call("commit", "", &[])?;
        let rows: serde_json::Value = serde_json::from_str(&s.article_rows("feed", "s")?)?;
        assert_eq!(rows.as_array().unwrap().len(), 3);
        assert_eq!(
            rows[0],
            json!({"origin":"feed","title":"A","date":"","image":null,"read":true,"link":"A"})
        );
        assert_eq!(rows[2]["title"], "C");
        assert_eq!(
            s.db.query_row(
                "SELECT group_concat(description) FROM rssArticles",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "keep"
        );
        let mut wrong = row("D");
        wrong["sort"] = json!("other");
        s.call("begin", "", &[])?;
        assert!(
            s.call(
                "rules",
                "saveArticles",
                page(json!([row("A"), wrong]), None).as_bytes()
            )
            .is_err()
        );
        s.call("rollback", "", &[])?;
        assert_eq!(
            s.db.query_row("SELECT count(*) FROM rssArticles", [], |r| r
                .get::<_, i64>(0))?,
            4
        );
        s.db.execute_batch("INSERT INTO rssSources(sourceUrl,sourceName,sourceIcon,enabled,singleUrl,articleStyle,lastUpdateTime)
            VALUES ('feed','Feed','',1,0,0,10)")?;
        for i in 0..3 {
            let input = serde_json::to_vec(&("feed", 10, i))?;
            s.application("articleStyle", &input)?;
            assert!(s.application("clearArticles", &input).is_err());
        }
        s.application("clearArticles", br#"["feed",10,0]"#)?;
        assert_eq!(s.article_rows("feed", "s")?, "[]");
        assert_eq!(
            s.db.query_row("SELECT count(*) FROM rssReadRecords", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }
}
