<?php

namespace KimaiPlugin\SheavesBundle\EventSubscriber;

use App\Entity\TimesheetMeta;
use App\Event\TimesheetCreatePreEvent;
use Symfony\Component\EventDispatcher\EventSubscriberInterface;
use Symfony\Component\Form\Extension\Core\Type\HiddenType;
use Symfony\Component\HttpFoundation\RequestStack;

/**
 * Saves the id Sheaves made for a new timesheet, sent in a request header, on the
 * timesheet itself.
 *
 * Kimai's API can't take custom fields when it creates a timesheet, only in a
 * second request afterwards. A create whose reply is lost would then leave an
 * entry with no id on it, and Sheaves could only guess which entry was its own.
 * Kimai saves a new timesheet and this event's changes in one database
 * transaction, so an entry never exists without the id it was sent with.
 */
final class CreateIdSubscriber implements EventSubscriberInterface
{
    public const HEADER = 'X-Sheaves-Create-Id';

    public function __construct(private readonly RequestStack $requests)
    {
    }

    public static function getSubscribedEvents(): array
    {
        return [TimesheetCreatePreEvent::class => ['onCreate', 100]];
    }

    public function onCreate(TimesheetCreatePreEvent $event): void
    {
        $timesheet = $event->getTimesheet();
        // A timesheet restarted or duplicated in Kimai's web UI starts as a copy of
        // another, custom fields included. A create id it didn't come with would
        // let Sheaves take it for an entry of its own, and the copied presence
        // describes a timer that has stopped. A new timesheet carries neither.
        foreach ([MetaFieldSubscriber::CREATE_ID, MetaFieldSubscriber::PRESENCE] as $name) {
            $timesheet->getMetaField($name)?->setValue(null);
        }
        $id = $this->requests->getMainRequest()?->headers->get(self::HEADER);
        // Sheaves sends a UUID. Anything else is left alone rather than stored.
        if ($id === null || preg_match('/^[0-9a-fA-F-]{32,36}$/', $id) !== 1) {
            return;
        }
        $field = $timesheet->getMetaField(MetaFieldSubscriber::CREATE_ID);
        if ($field === null) {
            $field = (new TimesheetMeta())
                ->setName(MetaFieldSubscriber::CREATE_ID)
                ->setType(HiddenType::class)
                ->setIsVisible(true);
            $timesheet->setMetaField($field);
        }
        $field->setValue(strtolower($id));
    }
}
