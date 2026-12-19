// Thank-you-page offer stub for the `thank_you_offer` format.
//
// Deliberately minimal: it asks the already-loaded storefront SDK for one `thank_you_offer`
// placement and renders nothing when the SDK is absent, unreachable or out of inventory. It reads
// no line items, no customer and no address, so a purchase confirmation never hands shopper data to
// the ad layer; the offer itself comes from the published setup, not from the order.
//
// Build target: `@shopify/ui-extensions-react/checkout` (Shopify's checkout extension runtime),
// installed by the merchant's app pipeline. This file is a stub, not part of the `sdk/` bundle.

import { useEffect, useState } from 'react';
import { render } from '@shopify/ui-extensions-react/checkout';

const FORMAT = 'thank_you_offer';

function ThankYouOffer() {
  const [offer, setOffer] = useState(null);

  useEffect(() => {
    const api = typeof window !== 'undefined' ? window.merchant : null;
    if (!api || typeof api.requestPlacement !== 'function') {
      return undefined;
    }
    let cancelled = false;
    api
      .requestPlacement(FORMAT)
      .then((placement) => {
        if (!cancelled && placement && placement.slides && placement.slides.length > 0) {
          setOffer(placement.slides[0]);
        }
      })
      .catch(() => {
        setOffer(null);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  if (!offer) {
    return null;
  }

  return (
    <s-block-stack spacing="base">
      <s-banner status="info" title="Sponsored">
        <s-stack direction="block" spacing="tight">
          <s-text>{offer.headline}</s-text>
          {offer.href ? (
            <s-link href={offer.href} target="_blank">
              {offer.cta_label}
            </s-link>
          ) : null}
        </s-stack>
      </s-banner>
    </s-block-stack>
  );
}

export default function () {
  render('merchant-thank-you-offer', () => <ThankYouOffer />);
}
