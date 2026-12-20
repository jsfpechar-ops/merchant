//! Candidate selection for `POST /v1/decide`.
//!
//! Paid candidates are tried in priority order. A candidate is skipped when the visitor is held
//! out, when its budget is spent, when a strict cap cannot be honoured without consent, or when
//! one of its counters is at its cap. If nothing paid can serve, the house candidate answers with
//! `decision_source = fallback`.

use crate::caps::{
    brand_limit, pacing_limit, page_type_matches, spend_key, visitor_limits, ConsumeLimit,
    ConsumeOutcome, CounterStore, StoreError,
};
use crate::catalog::{house_candidate, Candidate};
use crate::holdout::{bucket_bp, in_holdout};
use sc_core::event::{DecisionSource, PageType};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct DecisionInput<'a> {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub page_type: PageType,
    pub category: Option<&'a str>,
    pub country: Option<&'a str>,
    /// Set only when the request carries a visitor that consent allows us to use. Frequency caps
    /// are keyed by it, and nothing else may read it.
    pub visitor: Option<Uuid>,
    /// Consented visitor id, or a random value drawn for this request only. Holdout bucketing
    /// hashes this, so unconsented traffic is assigned per pageview and never remembered.
    pub holdout_subject: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub campaign_id: u64,
    pub line_item_id: u64,
    pub creative_id: u64,
    pub decision_source: DecisionSource,
}

pub async fn select(
    store: &dyn CounterStore,
    candidates: &[Candidate],
    input: &DecisionInput<'_>,
) -> Result<Option<Selection>, StoreError> {
    for candidate in candidates.iter().filter(|c| !c.is_house_fallback) {
        if try_paid(store, candidate, input).await? {
            return Ok(Some(selection(candidate, DecisionSource::Decision)));
        }
    }
    Ok(house_candidate(candidates)
        .filter(|house| country_matches(house, input))
        .map(|house| selection(house, DecisionSource::Fallback)))
}

fn selection(candidate: &Candidate, decision_source: DecisionSource) -> Selection {
    Selection {
        campaign_id: candidate.campaign_id,
        line_item_id: candidate.line_item_id,
        creative_id: candidate.creative_id,
        decision_source,
    }
}

async fn try_paid(
    store: &dyn CounterStore,
    candidate: &Candidate,
    input: &DecisionInput<'_>,
) -> Result<bool, StoreError> {
    if !targets(candidate, input) {
        return Ok(false);
    }
    if candidate.holdout_bp > 0 {
        let bucket = bucket_bp(
            input.tenant_id,
            input.shop_id,
            candidate.holdout_experiment_id,
            input.holdout_subject,
        );
        if in_holdout(bucket, candidate.holdout_bp) {
            return Ok(false);
        }
    }
    let Some(limits) = serve_limits(candidate, input) else {
        return Ok(false);
    };
    if candidate.budget_minor > 0 {
        let spent = store
            .get_minor(&spend_key(input.tenant_id, candidate.campaign_id))
            .await?;
        if spent >= candidate.budget_minor {
            return Ok(false);
        }
    }
    Ok(store.consume(&limits).await? == ConsumeOutcome::Allowed)
}

fn targets(candidate: &Candidate, input: &DecisionInput<'_>) -> bool {
    page_type_matches(&candidate.page_types, input.page_type)
        && (candidate.categories.is_empty()
            || input
                .category
                .is_some_and(|category| candidate.categories.iter().any(|c| c == category)))
        && country_matches(candidate, input)
}

fn country_matches(candidate: &Candidate, input: &DecisionInput<'_>) -> bool {
    candidate.countries.is_empty()
        || input.country.is_some_and(|code| {
            candidate
                .countries
                .iter()
                .any(|country| country.eq_ignore_ascii_case(code))
        })
}

/// The counters that must all have headroom before this candidate may serve. `None` means the
/// candidate is excluded outright: it carries visitor caps, the visitor is not consented, and the
/// line item is marked `strict_cap`.
fn serve_limits(candidate: &Candidate, input: &DecisionInput<'_>) -> Option<Vec<ConsumeLimit>> {
    let mut limits = Vec::new();
    if let Some(per_minute) = candidate.pacing_per_minute {
        limits.push(pacing_limit(
            input.tenant_id,
            candidate.campaign_id,
            u64::from(per_minute),
        ));
    }
    if let Some(per_day) = candidate.brand_cap_per_day {
        match input.visitor {
            Some(visitor) => limits.push(brand_limit(
                input.tenant_id,
                input.shop_id,
                candidate.sponsor_id,
                visitor,
                u64::from(per_day),
            )),
            None if candidate.strict_cap => return None,
            None => {}
        }
    }
    if !candidate.freq_cap.is_empty() {
        match input.visitor {
            Some(visitor) => limits.extend(visitor_limits(
                input.tenant_id,
                input.shop_id,
                candidate.line_item_id,
                visitor,
                &candidate.freq_cap,
            )),
            None if candidate.strict_cap => return None,
            None => {}
        }
    }
    Some(limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::testing::MemoryCounterStore;
    use crate::caps::{visitor_hash, FrequencyCaps};
    use crate::catalog::{DecisionCatalog, PlacementKey};

    const TENANT: u64 = 10;
    const SHOP: u64 = 20;
    const PLACEMENT: u64 = 1;
    const PAID_LI: u64 = 300;
    const PAID_CAMPAIGN: u64 = 200;
    const PAID_CREATIVE: u64 = 400;
    const HOUSE_CREATIVE: u64 = 401;

    fn visitor() -> Uuid {
        Uuid::parse_str("0193c8a4-b211-7000-8000-000000000001").expect("uuid")
    }

    fn house() -> Candidate {
        Candidate {
            campaign_id: 0,
            line_item_id: 0,
            creative_id: HOUSE_CREATIVE,
            sponsor_id: 0,
            budget_minor: 0,
            freq_cap: FrequencyCaps::default(),
            pacing_per_minute: None,
            brand_cap_per_day: None,
            strict_cap: false,
            holdout_experiment_id: 0,
            holdout_bp: 0,
            is_house_fallback: true,
            page_types: vec![],
            categories: vec![],
            countries: vec![],
        }
    }

    fn paid() -> Candidate {
        Candidate {
            campaign_id: PAID_CAMPAIGN,
            line_item_id: PAID_LI,
            creative_id: PAID_CREATIVE,
            sponsor_id: 9,
            budget_minor: 0,
            freq_cap: FrequencyCaps::default(),
            pacing_per_minute: None,
            brand_cap_per_day: None,
            strict_cap: false,
            holdout_experiment_id: 5,
            holdout_bp: 0,
            is_house_fallback: false,
            page_types: vec![],
            categories: vec![],
            countries: vec![],
        }
    }

    fn input(visitor: Option<Uuid>) -> DecisionInput<'static> {
        DecisionInput {
            tenant_id: TENANT,
            shop_id: SHOP,
            page_type: PageType::Category,
            category: Some("running-shoes"),
            country: None,
            visitor,
            holdout_subject: visitor.unwrap_or_else(Uuid::new_v4),
        }
    }

    fn candidates(paid: Candidate) -> Vec<Candidate> {
        vec![paid, house()]
    }

    #[tokio::test]
    async fn eligible_paid_candidate_wins_over_house() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let selected = select(&store, &candidates(paid()), &input(Some(visitor()))).await?;
        assert_eq!(
            selected,
            Some(Selection {
                campaign_id: PAID_CAMPAIGN,
                line_item_id: PAID_LI,
                creative_id: PAID_CREATIVE,
                decision_source: DecisionSource::Decision,
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn third_request_for_a_visitor_with_cap_two_falls_back_to_house() -> Result<(), StoreError>
    {
        let store = MemoryCounterStore::default();
        let mut capped = paid();
        capped.freq_cap = FrequencyCaps {
            per_day: Some(2),
            ..FrequencyCaps::default()
        };
        let list = candidates(capped);
        let request = input(Some(visitor()));

        for _ in 0..2 {
            let picked = select(&store, &list, &request)
                .await?
                .map(|s| s.decision_source);
            assert_eq!(picked, Some(DecisionSource::Decision));
        }
        let third = select(&store, &list, &request).await?;
        assert_eq!(third.map(|s| s.creative_id), Some(HOUSE_CREATIVE));
        assert_eq!(
            third.map(|s| s.decision_source),
            Some(DecisionSource::Fallback)
        );
        Ok(())
    }

    #[tokio::test]
    async fn budget_exhaustion_cuts_off_immediately_for_unconsented_requests(
    ) -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut budgeted = paid();
        budgeted.budget_minor = 10_000;
        let list = candidates(budgeted);
        let key = spend_key(TENANT, PAID_CAMPAIGN);

        store.set_minor(&key, 9_999);
        let below = select(&store, &list, &input(None)).await?;
        assert_eq!(
            below.map(|s| s.decision_source),
            Some(DecisionSource::Decision)
        );

        store.set_minor(&key, 10_000);
        let exhausted = select(&store, &list, &input(None)).await?;
        assert_eq!(exhausted.map(|s| s.creative_id), Some(HOUSE_CREATIVE));
        Ok(())
    }

    #[tokio::test]
    async fn unconsented_request_writes_no_visitor_keys() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut capped = paid();
        capped.freq_cap = FrequencyCaps {
            per_minute: Some(5),
            per_session_30m: Some(5),
            per_hour: Some(5),
            per_day: Some(5),
            lifetime: Some(5),
        };
        let list = candidates(capped);

        let picked = select(&store, &list, &input(None)).await?;
        assert_eq!(
            picked.map(|s| s.decision_source),
            Some(DecisionSource::Decision)
        );
        assert!(
            store.written_keys().is_empty(),
            "no visitor cap keys without consent"
        );
        Ok(())
    }

    #[tokio::test]
    async fn strict_cap_excludes_capped_line_item_without_consent() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut strict = paid();
        strict.strict_cap = true;
        strict.freq_cap = FrequencyCaps {
            per_day: Some(1),
            ..FrequencyCaps::default()
        };
        let picked = select(&store, &candidates(strict), &input(None)).await?;
        assert_eq!(picked.map(|s| s.creative_id), Some(HOUSE_CREATIVE));
        assert!(store.written_keys().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn consented_request_writes_only_its_own_visitor_keys() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut capped = paid();
        capped.freq_cap = FrequencyCaps {
            per_day: Some(1),
            ..FrequencyCaps::default()
        };
        let list = candidates(capped);
        select(&store, &list, &input(None)).await?;
        select(&store, &list, &input(Some(visitor()))).await?;
        let hash = visitor_hash(visitor());
        assert!(store
            .written_keys()
            .iter()
            .all(|key| key.contains(hash.as_str())));
        assert_eq!(store.written_keys().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn holdout_is_stable_for_the_same_consented_visitor() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut held = paid();
        held.holdout_bp = 5_000;
        let list = candidates(held.clone());
        let request = input(Some(visitor()));

        let first = select(&store, &list, &request).await?;
        for _ in 0..10 {
            assert_eq!(select(&store, &list, &request).await?, first);
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_holdout_always_serves_house() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut held = paid();
        held.holdout_bp = 10_000;
        let list = candidates(held);
        for _ in 0..5 {
            let picked = select(&store, &list, &input(None)).await?;
            assert_eq!(
                picked.map(|s| s.decision_source),
                Some(DecisionSource::Fallback)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pacing_limits_serves_per_minute() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut paced = paid();
        paced.pacing_per_minute = Some(1);
        let list = candidates(paced);
        assert_eq!(
            select(&store, &list, &input(None))
                .await?
                .map(|s| s.decision_source),
            Some(DecisionSource::Decision)
        );
        assert_eq!(
            select(&store, &list, &input(None))
                .await?
                .map(|s| s.decision_source),
            Some(DecisionSource::Fallback)
        );
        Ok(())
    }

    #[tokio::test]
    async fn brand_cap_is_shared_per_consented_visitor_across_line_items_of_a_sponsor(
    ) -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut first = paid();
        first.brand_cap_per_day = Some(1);
        let mut second = paid();
        second.line_item_id = 301;
        second.campaign_id = 201;
        second.creative_id = 402;
        second.brand_cap_per_day = Some(1);

        let list = vec![first, second, house()];
        let visitor_a = visitor();
        let visitor_b = Uuid::parse_str("0193c8a4-b211-7000-8000-000000000002").expect("uuid");

        // Visitor A hits the sponsor cap on the first campaign and falls back on the second.
        let picked = select(&store, &list, &input(Some(visitor_a))).await?;
        assert_eq!(picked.map(|s| s.creative_id), Some(PAID_CREATIVE));
        let next = select(&store, &list, &input(Some(visitor_a))).await?;
        assert_eq!(next.map(|s| s.creative_id), Some(HOUSE_CREATIVE));

        // Visitor B has its own brand-cap budget and is not blocked by Visitor A.
        let other = select(&store, &list, &input(Some(visitor_b))).await?;
        assert_eq!(other.map(|s| s.creative_id), Some(PAID_CREATIVE));

        // Unconsented requests write zero brand-cap keys and respect strict_cap.
        let unconsented_store = MemoryCounterStore::default();
        let mut strict_brand = paid();
        strict_brand.brand_cap_per_day = Some(1);
        strict_brand.strict_cap = true;
        let strict_pick =
            select(&unconsented_store, &candidates(strict_brand), &input(None)).await?;
        assert_eq!(strict_pick.map(|s| s.creative_id), Some(HOUSE_CREATIVE));
        assert!(unconsented_store.written_keys().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn targeting_skips_candidates_for_other_page_types_and_categories(
    ) -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut targeted = paid();
        targeted.page_types = vec![PageType::Cart];
        let picked = select(&store, &candidates(targeted), &input(None)).await?;
        assert_eq!(
            picked.map(|s| s.decision_source),
            Some(DecisionSource::Fallback)
        );

        let mut by_category = paid();
        by_category.categories = vec!["hiking".into()];
        let picked = select(&store, &candidates(by_category), &input(None)).await?;
        assert_eq!(
            picked.map(|s| s.decision_source),
            Some(DecisionSource::Fallback)
        );
        Ok(())
    }

    #[tokio::test]
    async fn country_targeting_matches_only_listed_countries() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut targeted = paid();
        targeted.countries = vec!["CZ".into(), "SK".into()];
        let list = candidates(targeted);

        let mut czech = input(None);
        czech.country = Some("cz");
        assert_eq!(
            select(&store, &list, &czech)
                .await?
                .map(|selection| selection.decision_source),
            Some(DecisionSource::Decision)
        );

        for country in [Some("DE"), None] {
            let mut request = input(None);
            request.country = country;
            assert_eq!(
                select(&store, &list, &request)
                    .await?
                    .map(|selection| selection.creative_id),
                Some(HOUSE_CREATIVE)
            );
        }

        let mut untargeted = input(None);
        untargeted.country = None;
        assert_eq!(
            select(&store, &candidates(paid()), &untargeted)
                .await?
                .map(|selection| selection.decision_source),
            Some(DecisionSource::Decision)
        );

        let mut targeted_house = house();
        targeted_house.countries = vec!["CZ".into()];
        let mut german = input(None);
        german.country = Some("DE");
        assert_eq!(select(&store, &[targeted_house], &german).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn no_house_and_no_eligible_paid_yields_none() -> Result<(), StoreError> {
        let store = MemoryCounterStore::default();
        let mut paid_only = paid();
        paid_only.holdout_bp = 10_000;
        let picked = select(&store, &[paid_only], &input(None)).await?;
        assert_eq!(picked, None);
        Ok(())
    }

    #[tokio::test]
    async fn store_failure_is_surfaced_not_swallowed() {
        let store = MemoryCounterStore::default();
        store.set_fail(true);
        let mut budgeted = paid();
        budgeted.budget_minor = 1;
        let result = select(&store, &candidates(budgeted), &input(None)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn catalog_placement_feeds_selection() -> Result<(), Box<dyn std::error::Error>> {
        let catalog = DecisionCatalog::from_json(
            br#"{"placements":[{"tenant_id":10,"shop_id":20,"placement_id":1,
            "candidates":[{"campaign_id":0,"line_item_id":0,"creative_id":401,"sponsor_id":0,
            "is_house_fallback":true}]}]}"#,
        )?;
        let key = PlacementKey {
            tenant_id: TENANT,
            shop_id: SHOP,
            placement_id: PLACEMENT,
        };
        let store = MemoryCounterStore::default();
        let candidates = catalog.candidates(key).ok_or("placement missing")?;
        let picked = select(&store, candidates, &input(None)).await?;
        assert_eq!(picked.map(|s| s.creative_id), Some(HOUSE_CREATIVE));
        Ok(())
    }
}
