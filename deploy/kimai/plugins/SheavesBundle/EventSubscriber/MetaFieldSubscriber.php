<?php

namespace KimaiPlugin\SheavesBundle\EventSubscriber;

use App\Entity\TimesheetMeta;
use App\Event\TimesheetMetaDefinitionEvent;
use Symfony\Component\EventDispatcher\EventSubscriberInterface;
use Symfony\Component\Form\Extension\Core\Type\HiddenType;

/**
 * Registers the custom fields Sheaves keeps on each timesheet. Kimai's API writes
 * only fields that a plugin has registered.
 *
 * Each field is a hidden input, so it stays out of the edit form, but is marked
 * visible: the API saves a field that isn't visible and then leaves it out of
 * every response, so Sheaves could never read it back.
 */
final class MetaFieldSubscriber implements EventSubscriberInterface
{
    /** When each Sheaves machine saw the user during this run, as JSON. */
    public const PRESENCE = 'sheaves_presence';

    /** The id of the Harvest time entry this timesheet was imported from. */
    public const HARVEST_ID = 'harvest_id';

    /** The id the Sheaves app made for this timesheet before creating it. */
    public const CREATE_ID = 'sheaves_create_id';

    /** The ids of the last updates and stops applied to this timesheet, as JSON. */
    public const CHANGES = 'sheaves_changes';

    /** Which Sheaves machine set this timesheet's end, and to what, as JSON. */
    public const END = 'sheaves_end';

    /** Every field Sheaves keeps. */
    public const ALL = [self::PRESENCE, self::HARVEST_ID, self::CREATE_ID, self::CHANGES, self::END];

    public static function getSubscribedEvents(): array
    {
        return [TimesheetMetaDefinitionEvent::class => ['onTimesheetMeta', 200]];
    }

    public function onTimesheetMeta(TimesheetMetaDefinitionEvent $event): void
    {
        foreach (self::ALL as $name) {
            $meta = (new TimesheetMeta())
                ->setName($name)
                ->setType(HiddenType::class)
                ->setIsVisible(true);
            $event->getEntity()->setMetaField($meta);
        }
    }
}
